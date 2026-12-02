//! Fills `repositoryIdentity` into project shells, as the real server's shell stream does
//! (`enrichProjectShells` in `apps/server/src/ws.ts`): clients match the same repository across
//! machines by it (the sidebar's by-project grouping, pull-request project assignment).
//!
//! Identities come from the project folder's git remotes ([`kiln_git::identity`]) and are cached
//! briefly, so subscribing (or a burst of project updates) does not run git for every project
//! every time. A folder with no usable remote has none (`null`).

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use kiln_protocol::orchestration::ProjectShell;
use serde_json::Value;

/// How long a resolved (or absent) identity is reused.
const TTL: Duration = Duration::from_secs(30);
/// A folder that makes git hang must not hold up the shell stream.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
const CONCURRENCY: usize = 16;

type Cache = Mutex<HashMap<String, (Instant, Option<Value>)>>;

fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn locked() -> MutexGuard<'static, HashMap<String, (Instant, Option<Value>)>> {
    cache().lock().unwrap_or_else(PoisonError::into_inner)
}

async fn identity_of(root: &str) -> Option<Value> {
    if let Some((at, found)) = locked().get(root)
        && at.elapsed() < TTL
    {
        return found.clone();
    }
    let path = crate::workspace::expand_home(root);
    // A lookup that timed out says nothing about the folder, so it is not remembered.
    let resolved = tokio::time::timeout(
        RESOLVE_TIMEOUT,
        kiln_git::identity::resolve_repository_identity(&path),
    )
    .await
    .ok()?;
    let found = resolved.and_then(|identity| serde_json::to_value(identity).ok());
    locked().insert(root.to_owned(), (Instant::now(), found.clone()));
    found
}

/// Sets each project's `repositoryIdentity` (to `null` when its folder has none).
pub(crate) async fn enrich(projects: &mut [ProjectShell]) {
    let roots: Vec<String> = projects.iter().map(|p| p.workspace_root.clone()).collect();
    let identities: Vec<Option<Value>> = futures::stream::iter(roots)
        .map(|root| async move { identity_of(&root).await })
        .buffered(CONCURRENCY)
        .collect()
        .await;
    for (project, identity) in projects.iter_mut().zip(identities) {
        project.repository_identity = Some(identity);
    }
}

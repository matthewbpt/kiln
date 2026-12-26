//! Importing Claude Code and Codex CLI sessions (IMP2; see
//! `docs/reference/import.md`, "CLI sessions").
//!
//! Two RPCs, scope `orchestration:operate`: `import.scanSessions` lists the sessions the enabled
//! Claude and Codex instances left on this computer, and `import.readSession` turns one into a
//! `ThreadProjection` that the wizard then writes with `import.applyThread`. The client never
//! sends a file path: it names a session, and the server resolves it against what it scanned.

pub mod build;
pub mod parse;
pub mod place;
pub mod scan;

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use chrono::{DateTime, SecondsFormat, Utc};
use kiln_protocol::auth::AuthScope;
use kiln_protocol::ids::ThreadId;
use kiln_protocol::import::{
    ReadSessionInput, ReadSessionResult, ScanSessionsInput, ScanSessionsResult, SessionEntry,
    SessionStatus,
};
use kiln_store::NativeSessionOwner;
use serde_json::json;

use self::build::{BuildInput, Existing, driver_name, thread_id};
use self::place::Exclusions;
use self::scan::Listing;
use crate::orchestrator::Orchestrator;
use crate::rpc::{Registry, RpcError};

/// The environment the sessions are looked for in: the server's own, unless a test says
/// otherwise.
#[derive(Clone, Debug)]
pub struct SessionEnv {
    pub home: PathBuf,
    /// Stands in for the server's environment variables (`CLAUDE_CONFIG_DIR`, `CODEX_HOME`).
    pub vars: Vec<(String, String)>,
    pub temp_folders: Vec<PathBuf>,
}

impl SessionEnv {
    fn var(&self, name: &str) -> Option<PathBuf> {
        self.vars
            .iter()
            .find(|(key, value)| key == name && !value.is_empty())
            .map(|(_, value)| PathBuf::from(value))
    }
}

/// The server's real environment.
fn process_var(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn fail(message: impl std::fmt::Display) -> RpcError {
    RpcError::Fail(json!({"_tag": "ImportError", "message": message.to_string()}))
}

type Instances = Vec<crate::providers::InstanceEnv>;

/// Everything the listing needs from this server.
struct Inputs {
    instances: Instances,
    env: Option<SessionEnv>,
    kiln_home: PathBuf,
    projects: Vec<PathBuf>,
    owners: Vec<NativeSessionOwner>,
}

impl Inputs {
    async fn gather(o: &Orchestrator, env: &Option<SessionEnv>) -> Result<Self, RpcError> {
        let (projects, owners) = o
            .blocking(|store| Ok((store.projects()?, store.native_session_owners()?)))
            .await
            .map_err(fail)?;
        Ok(Self {
            instances: o.inner.providers.enabled_environments(),
            env: env.clone(),
            kiln_home: o.inner.home.clone(),
            projects: projects
                .into_iter()
                .map(|p| PathBuf::from(p.workspace_root))
                .collect(),
            owners,
        })
    }

    /// Enough to find a session's transcript.
    fn for_transcripts(o: &Orchestrator) -> Self {
        Self {
            instances: o.inner.providers.enabled_environments(),
            env: o.inner.session_env.clone(),
            kiln_home: o.inner.home.clone(),
            projects: Vec::new(),
            owners: Vec::new(),
        }
    }

    fn home(&self) -> PathBuf {
        self.env
            .as_ref()
            .map_or_else(crate::user_home, |e| e.home.clone())
    }

    fn roots(&self) -> Vec<scan::Root> {
        let home = self.home();
        match &self.env {
            Some(env) => scan::roots(&self.instances, &|v| env.var(v), &home),
            None => scan::roots(&self.instances, &process_var, &home),
        }
    }

    fn exclusions(&self) -> Exclusions {
        let temp = self
            .env
            .as_ref()
            .map_or_else(place::system_temp_folders, |e| e.temp_folders.clone());
        Exclusions::new(&self.home(), &self.kiln_home, temp)
    }
}

struct Listed {
    listing: Listing,
    entry: SessionEntry,
    /// The thread an earlier import made of it, with how many runs it has had.
    existing: Option<NativeSessionOwner>,
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The sessions worth listing, newest first (spec: "What is listed").
fn list(inputs: &Inputs, include_older: bool, now: SystemTime) -> (Vec<Listed>, bool) {
    let scan = scan::scan(&inputs.roots(), include_older, now);
    let exclusions = inputs.exclusions();
    let mut listed = Vec::new();
    for listing in scan.sessions {
        let own = thread_id(&listing.instance_id, &listing.session_id);
        let owners: Vec<&NativeSessionOwner> = inputs
            .owners
            .iter()
            .filter(|o| o.native_id == listing.session_id)
            .collect();
        // A session another thread here holds is never listed again.
        if owners.iter().any(|o| o.thread_id != own) {
            continue;
        }
        let existing = owners.first().map(|o| (*o).clone());
        let Some(cwd) = listing.cwd.clone() else {
            continue;
        };
        let folder = Path::new(&cwd);
        if exclusions.excludes(folder) {
            continue;
        }
        let placement = place::place(folder, &inputs.projects);
        let status = match &existing {
            None => SessionStatus::New,
            Some(owner) if owner.runs > 0 => SessionStatus::Imported,
            Some(owner) => {
                let at = owner
                    .updated_at
                    .as_deref()
                    .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                    .map(|t| t.with_timezone(&Utc));
                // Thread times are kept to the millisecond; a file's are finer.
                if at.is_some_and(|at| {
                    listing.last_active.timestamp_millis() > at.timestamp_millis()
                }) {
                    SessionStatus::Changed
                } else {
                    SessionStatus::Imported
                }
            }
        };
        let entry = SessionEntry {
            provider: driver_name(listing.provider).to_owned(),
            provider_instance_id: listing.instance_id.clone(),
            session_id: listing.session_id.clone(),
            title: listing.title.clone(),
            folder: cwd,
            project_root: placement.project_root,
            worktree_path: placement.worktree_path,
            branch: placement.branch,
            last_activity: iso(listing.last_active),
            started_by_app: listing.started_by_app,
            status,
        };
        listed.push(Listed {
            listing,
            entry,
            existing,
        });
    }
    (listed, scan.truncated)
}

async fn scan_sessions(
    o: &Orchestrator,
    env: &Option<SessionEnv>,
    input: ScanSessionsInput,
) -> Result<ScanSessionsResult, RpcError> {
    let inputs = Inputs::gather(o, env).await?;
    tokio::task::spawn_blocking(move || {
        let (listed, truncated) = list(&inputs, input.include_older, SystemTime::now());
        ScanSessionsResult {
            sessions: listed.into_iter().map(|l| l.entry).collect(),
            truncated,
        }
    })
    .await
    .map_err(fail)
}

async fn read_session(
    o: &Orchestrator,
    env: &Option<SessionEnv>,
    input: ReadSessionInput,
) -> Result<ReadSessionResult, RpcError> {
    let inputs = Inputs::gather(o, env).await?;
    let wanted = input.clone();
    let found = tokio::task::spawn_blocking(move || {
        let roots = inputs.roots();
        let (listed, _) = list(&inputs, true, SystemTime::now());
        let found = listed.into_iter().find(|l| {
            l.entry.provider_instance_id == wanted.provider_instance_id
                && l.entry.session_id == wanted.session_id
        })?;
        let root = roots
            .into_iter()
            .find(|r| r.instance_id == found.listing.instance_id)?;
        let parsed = scan::read_transcript(&root, &found.listing.path, found.listing.last_active);
        Some((found, parsed, inputs.projects.clone()))
    })
    .await
    .map_err(fail)?;
    let Some((found, parsed, _)) = found else {
        return Err(fail("That session is not on this computer any more."));
    };
    let Some(parsed) = parsed else {
        return Err(fail("That session holds no conversation to import."));
    };
    if found.existing.as_ref().is_some_and(|e| e.runs > 0) {
        return Err(fail(
            "That session's thread has run here, so it is left as it is.",
        ));
    }
    let model = parsed
        .model
        .clone()
        .or_else(|| o.inner.providers.default_model(&found.listing.instance_id))
        .ok_or_else(|| {
            fail(format!(
                "No model is known for {}.",
                found.listing.instance_id
            ))
        })?;
    let existing = match &found.existing {
        Some(_) => {
            let id = ThreadId::new(thread_id(
                &found.listing.instance_id,
                &found.listing.session_id,
            ));
            o.projection(&id).await.ok().flatten().map(|p| Existing {
                thread: serde_json::to_value(&p.thread).unwrap_or_default(),
            })
        }
        None => None,
    };
    let placement = place::Placement {
        project_root: found.entry.project_root.clone(),
        worktree_path: found.entry.worktree_path.clone(),
        branch: found.entry.branch.clone(),
    };
    let (projection, notes) = build::build(&BuildInput {
        instance_id: &found.listing.instance_id,
        provider: found.listing.provider,
        parsed: &parsed,
        title: found.entry.title.clone(),
        last_active: found.listing.last_active,
        placement: &placement,
        model,
        existing: existing.as_ref(),
    })
    .map_err(fail)?;
    Ok(ReadSessionResult { projection, notes })
}

pub(crate) fn register(registry: &mut Registry, orchestrator: &Orchestrator) {
    let (o, e) = (orchestrator.clone(), orchestrator.inner.session_env.clone());
    registry.register_unary(
        "import.scanSessions",
        AuthScope::OrchestrationOperate,
        move |_, input: ScanSessionsInput| {
            let (o, e) = (o.clone(), e.clone());
            async move { scan_sessions(&o, &e, input).await }
        },
    );
    let o = orchestrator.clone();
    registry.register_unary(
        "import.readSession",
        AuthScope::OrchestrationOperate,
        move |_, input: ReadSessionInput| {
            let (o, e) = (o.clone(), o.inner.session_env.clone());
            async move { read_session(&o, &e, input).await }
        },
    );
}

/// Whether the transcript of `session_id` is still in the config folder of `instance_id`'s
/// provider (Claude Code deletes old ones). Reads the disk; call it off the async runtime.
fn transcript_exists_blocking(inputs: &Inputs, instance_id: &str, session_id: &str) -> bool {
    let roots = inputs.roots();
    let Some(wanted) = roots
        .iter()
        .find(|r| r.instance_id == instance_id)
        .map(|r| r.provider)
    else {
        return false;
    };
    // An instance whose folder another one owns reads the same transcripts.
    roots
        .iter()
        .filter(|r| r.provider == wanted)
        .any(|r| scan::has_transcript(r, session_id))
}

pub(crate) async fn transcript_exists(
    o: &Orchestrator,
    instance_id: &str,
    session_id: &str,
) -> bool {
    let inputs = Inputs::for_transcripts(o);
    let (instance, session) = (instance_id.to_owned(), session_id.to_owned());
    tokio::task::spawn_blocking(move || transcript_exists_blocking(&inputs, &instance, &session))
        .await
        .unwrap_or(true)
}

/// The transcript of a Claude session.
pub(crate) struct ClaudeTranscript {
    pub path: PathBuf,
    /// What the instance's own sessions sign their rows with.
    pub entrypoint: String,
}

/// The newest transcript of `session_id` in any Claude config folder: an instance whose folder
/// another one owns reads the same transcripts.
pub(crate) async fn claude_transcript(
    o: &Orchestrator,
    instance_id: &str,
    session_id: &str,
) -> Option<ClaudeTranscript> {
    let inputs = Inputs::for_transcripts(o);
    let (_, _, env) = inputs
        .instances
        .iter()
        .find(|(id, _, _)| id == instance_id)?;
    let entrypoint = kiln_providers::claude::args::entrypoint(env).to_owned();
    let session = session_id.to_owned();
    let path = tokio::task::spawn_blocking(move || {
        inputs
            .roots()
            .iter()
            .filter(|root| root.provider == parse::Provider::Claude)
            .filter_map(|root| scan::claude_transcript(root, &session))
            .max_by_key(|(modified, _)| *modified)
    })
    .await
    .ok()??
    .1;
    Some(ClaudeTranscript { path, entrypoint })
}

/// Whether this computer holds a Claude Code or Codex transcript from the last 30 days, judged by
/// file time alone (the first-run offer).
pub fn any_recent_session() -> bool {
    let instances: Instances = vec![
        ("claudeAgent".into(), "claudeAgent".into(), Vec::new()),
        ("codex".into(), "codex".into(), Vec::new()),
    ];
    let roots = scan::roots(&instances, &process_var, &crate::user_home());
    scan::any_recent(&roots, SystemTime::now())
}

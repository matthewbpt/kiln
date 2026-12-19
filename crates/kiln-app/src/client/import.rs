//! The import wizard's backend work (IMP1, spec: `fa800c2:docs/reference/import.md`): open a source,
//! read its catalog, and run the chosen plan against this app's own server.
//!
//! A local install is read with `kiln_server::import::local` (a copy of its database; the install
//! itself is never written); another environment is paired like "Add environment" and read
//! over its RPCs.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use kiln_client::import::remote::RemoteSource;
use kiln_client::import::sessions::SessionsSource;
use kiln_client::import::{ImportError, ImportSource, engine};
use kiln_client::pairing::PairingTarget;
use kiln_protocol::ids::ThreadId as WireThreadId;
use kiln_protocol::import::{ImportCatalog, SettingsReport, SourceKind};
use kiln_protocol::orchestration::{ChatAttachment, ThreadProjection};
use kiln_server::import::local::LocalInstall;
use kiln_server::import::settings::{map_server_settings, read_home_settings, write_home_settings};
use serde_json::Value;

use super::Shared;
use crate::model::Update;
use crate::model::import::{
    FinishedImport, ImportEvent, LoadedSource, LocalProject, SourceRequest,
};

/// A T3 data folder on this computer, as an import source.
struct LocalSource {
    install: Mutex<LocalInstall>,
    same_machine: bool,
}

#[async_trait]
impl ImportSource for LocalSource {
    async fn catalog(&self) -> Result<ImportCatalog, ImportError> {
        let mut catalog = self
            .install
            .lock()
            .unwrap()
            .catalog()
            .map_err(|e| ImportError::Source(e.to_string()))?;
        catalog.same_machine = self.same_machine;
        Ok(catalog)
    }

    async fn thread(&self, id: &WireThreadId) -> Result<ThreadProjection, ImportError> {
        self.install
            .lock()
            .unwrap()
            .thread(id)
            .map_err(|e| ImportError::Source(e.to_string()))
    }

    async fn attachment(
        &self,
        attachment: &ChatAttachment,
    ) -> Result<Option<Vec<u8>>, ImportError> {
        let path = self
            .install
            .lock()
            .unwrap()
            .attachment_path(attachment.id.as_str());
        Ok(path.and_then(|path| std::fs::read(path).ok()))
    }

    async fn server_settings(&self) -> Option<Value> {
        self.install.lock().unwrap().settings_file("settings.json")
    }

    async fn client_settings(&self) -> Option<Value> {
        self.install
            .lock()
            .unwrap()
            .settings_file("client-settings.json")
    }
}

/// An opened source, kept between "Continue" and "Import".
pub(super) struct ImportSession {
    source: Arc<dyn ImportSource>,
    catalog: ImportCatalog,
    cancel: Arc<AtomicBool>,
}

/// `~` at the start of a typed path is the home folder.
fn expand(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => std::env::home_dir().unwrap_or_default().join(rest),
        None if path == "~" => std::env::home_dir().unwrap_or_default(),
        None => PathBuf::from(path),
    }
}

async fn open(
    shared: &Arc<Shared>,
    request: SourceRequest,
) -> Result<Arc<dyn ImportSource>, String> {
    match request {
        SourceRequest::Local {
            path,
            other_machine,
        } => {
            let path = expand(&path);
            let install = tokio::task::spawn_blocking(move || LocalInstall::open(&path))
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())?;
            Ok(Arc::new(LocalSource {
                install: Mutex::new(install),
                same_machine: !other_machine,
            }))
        }
        SourceRequest::Sessions { include_older } => {
            // The app's own server reads the CLI sessions on this computer.
            let local = shared
                .local_client()
                .ok_or("This app's own server is not running, so there is nowhere to import to.")?;
            Ok(Arc::new(SessionsSource::new(local, include_older)))
        }
        SourceRequest::Remote { target, code } => {
            let parsed = match code.as_deref() {
                Some(code) => PairingTarget::from_host_and_code(&target, code),
                None => PairingTarget::parse(&target),
            }
            .map_err(|e| e.to_string())?;
            // Paired like "Add environment": it stays in the list, and can be removed there.
            let env = shared
                .registry
                .pair(&parsed, &shared.identity)
                .await
                .map_err(|e| e.to_string())?;
            Ok(Arc::new(RemoteSource::new(env)))
        }
    }
}

/// Opens the source and reads what the wizard shows.
pub(super) async fn load(shared: Arc<Shared>, request: SourceRequest) {
    let result = load_inner(&shared, request).await;
    let event = match result {
        Ok((session, loaded)) => {
            *shared.import.lock().unwrap() = Some(session);
            ImportEvent::Loaded(Ok(Box::new(loaded)))
        }
        Err(message) => ImportEvent::Loaded(Err(message)),
    };
    shared.broadcast(Update::Import(event));
}

async fn load_inner(
    shared: &Arc<Shared>,
    request: SourceRequest,
) -> Result<(ImportSession, LoadedSource), String> {
    let target = shared
        .local_client()
        .ok_or("This app's own server is not running, so there is nowhere to import to.")?;
    let source = open(shared, request).await?;
    let catalog = source.catalog().await.map_err(|e| e.to_string())?;
    if catalog.kind != SourceKind::Sessions && catalog.source_id == target.environment_id() {
        return Err("That is this app's own server.".into());
    }
    let shell = target.shell().get();
    let local_projects = shell
        .projects
        .values()
        .map(|p| LocalProject {
            id: p.id.clone(),
            title: p.title.clone(),
            workspace_root: p.workspace_root.clone(),
        })
        .collect();
    let existing_threads: BTreeSet<WireThreadId> = shell
        .threads
        .keys()
        .chain(shell.archived_threads.keys())
        .cloned()
        .collect();
    let existing_folders = catalog
        .projects
        .iter()
        .map(|p| p.workspace_root.clone())
        .filter(|root| std::path::Path::new(root).is_dir())
        .collect();
    let home = shared.home.get().cloned().unwrap_or_default();
    let server = source.server_settings().await;
    let mapped = map_server_settings(
        server.as_ref().unwrap_or(&Value::Null),
        &read_home_settings(&home),
    );
    let loaded = LoadedSource {
        catalog: catalog.clone(),
        local_projects,
        existing_threads,
        server_settings: mapped.report,
        client_settings: source.client_settings().await,
        default_model: mapped.default_model_selection,
        existing_folders,
    };
    Ok((
        ImportSession {
            source,
            catalog,
            cancel: Arc::new(AtomicBool::new(false)),
        },
        loaded,
    ))
}

/// Runs the plan, reporting progress, and writes the server settings when asked.
pub(super) async fn run(
    shared: Arc<Shared>,
    plan: kiln_client::import::plan::ImportPlan,
    settings: bool,
) {
    let finished = run_inner(&shared, plan, settings).await;
    shared.broadcast(Update::Import(ImportEvent::Finished(Box::new(finished))));
}

async fn run_inner(
    shared: &Arc<Shared>,
    plan: kiln_client::import::plan::ImportPlan,
    settings: bool,
) -> FinishedImport {
    let failed = |error: String| FinishedImport {
        report: engine::ImportReport::default(),
        server_settings: None,
        client_settings: None,
        default_model: None,
        error: Some(error),
    };
    let Some(target) = shared.local_client() else {
        return failed("This app's own server is not running.".into());
    };
    let Some((source, catalog, cancel)) = shared
        .import
        .lock()
        .unwrap()
        .as_ref()
        .map(|s| (s.source.clone(), s.catalog.clone(), s.cancel.clone()))
    else {
        return failed("The source is no longer open; start again.".into());
    };
    cancel.store(false, Ordering::Relaxed);
    let progress_shared = shared.clone();
    let progress = move |step: engine::Progress| {
        if let engine::Progress::Thread { done, total, title } = step {
            progress_shared.broadcast(Update::Import(ImportEvent::Progress { done, total, title }));
        }
    };
    let report = engine::run(
        &plan,
        &catalog,
        source.as_ref(),
        &target,
        &cancel,
        &progress,
    )
    .await;
    let mut finished = FinishedImport {
        report,
        server_settings: None,
        client_settings: None,
        default_model: None,
        error: None,
    };
    if settings && !finished.report.cancelled {
        let home = shared.home.get().cloned().unwrap_or_default();
        let server = source.server_settings().await.unwrap_or(Value::Null);
        let mapped = map_server_settings(&server, &read_home_settings(&home));
        let written: SettingsReport = mapped.report;
        if !written.applied.is_empty()
            && let Err(error) = write_home_settings(&home, &mapped.merged)
        {
            finished.error = Some(format!("Writing settings.json: {error}"));
        } else if written
            .applied
            .iter()
            .any(|line| line.key.starts_with(kiln_server::provider_settings::KEY))
            && let Some(local) = shared
                .local_environment_id
                .as_deref()
                .and_then(|id| shared.registry.get(id))
        {
            // The embedded server reads its provider instances again (as Check again does).
            if let Err(error) = local
                .call("server.refreshProviders", serde_json::json!({}))
                .await
            {
                tracing::warn!(%error, "refreshing providers after the import failed");
            }
        }
        finished.server_settings = Some(written);
        finished.default_model = mapped.default_model_selection;
        finished.client_settings = source.client_settings().await;
    }
    finished
}

pub(super) fn cancel(shared: &Shared) {
    if let Some(session) = shared.import.lock().unwrap().as_ref() {
        session.cancel.store(true, Ordering::Relaxed);
    }
}

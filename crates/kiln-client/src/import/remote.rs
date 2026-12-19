//! Another environment as an import source: its shell snapshot for the catalog, then
//! `orchestration.getThreadProjection` for each thread (spec: `fa800c2:docs/reference/import.md` §3).
//!
//! The projection a server sends leaves a tool's output out (`outputOmitted: true`); the full
//! item comes from `orchestration.getTurnItem`, so it is fetched here.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::{StreamExt, stream};
use kiln_protocol::ids::{ProjectId, ThreadId};
use kiln_protocol::import::{CatalogProject, CatalogThread, ImportCatalog, SourceKind};
use kiln_protocol::orchestration::{ChatAttachment, ThreadProjection, ThreadShell};
use kiln_protocol::server_config::default_server_settings;
use serde_json::{Value, json};

use super::{ImportError, ImportSource};
use crate::environment::EnvironmentClient;
use crate::shell::SyncStatus;

pub struct RemoteSource {
    env: Arc<EnvironmentClient>,
}

impl RemoteSource {
    pub fn new(env: Arc<EnvironmentClient>) -> Self {
        Self { env }
    }

    async fn wait_until_live(&self) -> Result<(), ImportError> {
        let mut changes = self.env.shell().subscribe();
        let wait = async {
            while self.env.shell().read().status != SyncStatus::Live {
                if !changes.changed().await {
                    break;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(30), wait)
            .await
            .map_err(|_| ImportError::Source("the environment did not finish syncing".into()))
    }

    /// Items whose output the projection left out, filled in from `getTurnItem`.
    async fn fill_omitted_outputs(&self, thread: &ThreadId, projection: &mut Value) {
        let omitted: Vec<(usize, String)> = projection["turnItems"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .filter(|(_, item)| item["outputOmitted"] == true)
            .filter_map(|(index, item)| Some((index, item["id"].as_str()?.to_owned())))
            .collect();
        let fetched: Vec<(usize, Option<Value>)> = stream::iter(omitted)
            .map(|(index, id)| async move {
                let answer = self
                    .env
                    .call(
                        "orchestration.getTurnItem",
                        json!({"threadId": thread, "itemId": id}),
                    )
                    .await
                    .ok();
                (
                    index,
                    answer.map(|a| a["item"].clone()).filter(Value::is_object),
                )
            })
            .buffer_unordered(8)
            .collect()
            .await;
        for (index, item) in fetched {
            // A failed fetch keeps the trimmed item: the transcript is complete, the output is not.
            if let Some(item) = item {
                projection["turnItems"][index] = item;
            }
        }
    }
}

fn catalog_thread(shell: &ThreadShell, archived: bool) -> CatalogThread {
    CatalogThread {
        id: shell.id.clone(),
        title: shell.title.clone(),
        archived,
        updated_at: shell.updated_at.to_string(),
        root_thread_id: shell.lineage.root_thread_id.clone(),
        is_child: shell.lineage.relationship_to_parent
            == Some(kiln_protocol::orchestration::ThreadRelationship::Subagent)
            || shell.lineage.side_chat == Some(true)
            || shell.lineage.workflow_step == Some(true),
        session: None,
    }
}

/// The top-level keys of `settings` whose value is not the default's.
fn changed_from_defaults(settings: &Value) -> Value {
    let defaults = default_server_settings();
    let changed: serde_json::Map<String, Value> = settings
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, value)| defaults.get(key.as_str()) != Some(*value))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    Value::Object(changed)
}

#[async_trait]
impl ImportSource for RemoteSource {
    async fn catalog(&self) -> Result<ImportCatalog, ImportError> {
        self.wait_until_live().await?;
        let (projects, active) = {
            let shell = self.env.shell().read();
            (
                shell.projects.values().cloned().collect::<Vec<_>>(),
                shell.threads.values().cloned().collect::<Vec<_>>(),
            )
        };
        // Archived threads are not in the live snapshot.
        let archived: Vec<ThreadShell> = self
            .env
            .call("orchestration.getArchivedShellSnapshot", json!({}))
            .await?["threads"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|thread| serde_json::from_value(thread.clone()).ok())
            .collect();
        let mut by_project: std::collections::BTreeMap<ProjectId, Vec<CatalogThread>> =
            Default::default();
        for (shell, archived) in active
            .iter()
            .map(|t| (t, t.archived_at.is_some()))
            .chain(archived.iter().map(|t| (t, true)))
        {
            by_project
                .entry(shell.project_id.clone())
                .or_default()
                .push(catalog_thread(shell, archived));
        }
        let record = self.env.record();
        Ok(ImportCatalog {
            kind: SourceKind::Remote,
            label: record.label.clone(),
            source_id: self.env.environment_id(),
            projects: projects
                .into_iter()
                .filter(|project| project.archived_at.as_ref().is_none_or(Option::is_none))
                .map(|project| {
                    let mut threads = by_project.remove(&project.id).unwrap_or_default();
                    threads.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
                    threads.dedup_by(|a, b| a.id == b.id);
                    CatalogProject {
                        repository_identity: project.repository_identity.clone().flatten(),
                        id: project.id,
                        title: project.title,
                        workspace_root: project.workspace_root,
                        threads,
                    }
                })
                .collect(),
            same_machine: false,
        })
    }

    async fn thread(&self, id: &ThreadId) -> Result<ThreadProjection, ImportError> {
        let mut projection = self
            .env
            .call("orchestration.getThreadProjection", json!({"threadId": id}))
            .await?;
        self.fill_omitted_outputs(id, &mut projection).await;
        serde_json::from_value(projection)
            .map_err(|e| ImportError::Source(format!("thread {id} did not decode: {e}")))
    }

    async fn attachment(
        &self,
        attachment: &ChatAttachment,
    ) -> Result<Option<Vec<u8>>, ImportError> {
        let Ok(url) = self
            .env
            .call(
                "assets.createUrl",
                json!({"resource": {"_tag": "attachment", "attachmentId": attachment.id}}),
            )
            .await
        else {
            return Ok(None);
        };
        let Some(relative) = url["relativeUrl"].as_str() else {
            return Ok(None);
        };
        let base = self.env.record().base_url;
        let response = reqwest::get(format!("{}{relative}", base.trim_end_matches('/')))
            .await
            .map_err(|e| ImportError::Source(e.to_string()))?;
        if !response.status().is_success() {
            return Ok(None);
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| ImportError::Source(e.to_string()))?;
        Ok(Some(bytes.to_vec()))
    }

    async fn server_settings(&self) -> Option<Value> {
        let settings = self.env.config().read().as_ref()?.settings.clone();
        Some(changed_from_defaults(&settings))
    }

    async fn client_settings(&self) -> Option<Value> {
        None
    }
}

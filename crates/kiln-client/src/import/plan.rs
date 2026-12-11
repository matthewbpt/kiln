//! What to import and where it goes.

use std::collections::BTreeSet;

use kiln_protocol::ids::{ProjectId, ThreadId};
use kiln_protocol::import::{CatalogProject, ImportCatalog, SourceKind};
use kiln_protocol::orchestration::ProjectShell;

/// Where a source project's threads go here.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectTarget {
    /// A project this environment already has.
    Existing(ProjectId),
    /// A new project (with the source's id) on this folder, which must exist.
    Create { workspace_root: String },
    /// Not decided: nothing can be imported for the project until it is.
    Unmapped,
    /// Left out on purpose.
    Skip,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectPlan {
    pub source_project: ProjectId,
    /// The top-level threads picked; their tasks and forks come with them.
    pub thread_ids: Vec<ThreadId>,
    pub target: ProjectTarget,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportPlan {
    pub source_id: String,
    pub same_machine: bool,
    pub projects: Vec<ProjectPlan>,
    /// Replace a thread this environment already has instead of leaving it.
    pub update_existing: bool,
}

/// The top-level threads of `project`, newest first, archived ones only when asked for.
pub fn listed_threads(project: &CatalogProject, include_archived: bool) -> Vec<ThreadId> {
    project
        .threads
        .iter()
        .filter(|t| !t.is_child && (include_archived || !t.archived))
        .map(|t| t.id.clone())
        .collect()
}

/// `picked` and every thread that belongs to one of them.
pub fn with_children(project: &CatalogProject, picked: &[ThreadId]) -> Vec<ThreadId> {
    let roots: BTreeSet<&ThreadId> = picked.iter().collect();
    project
        .threads
        .iter()
        .filter(|t| roots.contains(&t.id) || roots.contains(&t.root_thread_id))
        .map(|t| t.id.clone())
        .collect()
}

/// The default target for a source project: the project here that is the same repository
/// (`repositoryIdentity`), else the same folder; else a new project on the same folder when it
/// exists on this computer; else undecided.
pub fn suggest_target(
    source: &CatalogProject,
    local: &[ProjectShell],
    folder_exists: &dyn Fn(&str) -> bool,
) -> ProjectTarget {
    let key = |project: &ProjectShell| -> Option<String> {
        project
            .repository_identity
            .as_ref()?
            .as_ref()?
            .get("canonicalKey")?
            .as_str()
            .map(str::to_owned)
    };
    let found = local
        .iter()
        .find(|p| p.id == source.id)
        .or_else(|| {
            let wanted = source.repository_key()?;
            local.iter().find(|p| key(p).as_deref() == Some(wanted))
        })
        .or_else(|| {
            local
                .iter()
                .find(|p| p.workspace_root == source.workspace_root)
        });
    match found {
        Some(project) => ProjectTarget::Existing(project.id.clone()),
        None if folder_exists(&source.workspace_root) => ProjectTarget::Create {
            workspace_root: source.workspace_root.clone(),
        },
        None => ProjectTarget::Unmapped,
    }
}

/// A project with every top-level thread selected (archived ones as asked), suggested target.
pub fn default_plan(
    catalog: &ImportCatalog,
    local: &[ProjectShell],
    include_archived: bool,
    folder_exists: &dyn Fn(&str) -> bool,
) -> ImportPlan {
    // CLI sessions start with nothing ticked, and a changed one updates its thread (IMP2).
    let sessions = catalog.kind == SourceKind::Sessions;
    ImportPlan {
        source_id: catalog.source_id.clone(),
        same_machine: catalog.same_machine,
        projects: catalog
            .projects
            .iter()
            .map(|project| ProjectPlan {
                source_project: project.id.clone(),
                thread_ids: if sessions {
                    Vec::new()
                } else {
                    listed_threads(project, include_archived)
                },
                target: suggest_target(project, local, folder_exists),
            })
            .collect(),
        update_existing: sessions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn catalog_project(id: &str, root: &str, key: Option<&str>) -> CatalogProject {
        serde_json::from_value(json!({
            "id": id, "title": id, "workspaceRoot": root,
            "repositoryIdentity": key.map(|k| json!({"canonicalKey": k})),
            "threads": [
                {"id": "t1", "title": "one", "archived": false, "updatedAt": "2", "rootThreadId": "t1", "isChild": false},
                {"id": "t1-task", "title": "task", "archived": false, "updatedAt": "2", "rootThreadId": "t1", "isChild": true},
                {"id": "t2", "title": "two", "archived": true, "updatedAt": "1", "rootThreadId": "t2", "isChild": false},
            ],
        }))
        .unwrap()
    }

    fn local_project(id: &str, root: &str, key: Option<&str>) -> ProjectShell {
        serde_json::from_value(json!({
            "id": id, "title": id, "workspaceRoot": root,
            "repositoryIdentity": key.map(|k| json!({"canonicalKey": k})),
            "defaultModelSelection": null, "scripts": [],
            "createdAt": "2026-01-01T00:00:00.000Z", "updatedAt": "2026-01-01T00:00:00.000Z",
        }))
        .unwrap()
    }

    #[test]
    fn a_project_maps_to_the_same_repository_here_before_the_same_folder() {
        let source = catalog_project("remote", "/Users/a/app", Some("github.com/a/app"));
        let local = [
            local_project("same-folder", "/Users/a/app", None),
            local_project("same-repo", "/home/b/app", Some("github.com/a/app")),
        ];
        let never = |_: &str| false;
        assert_eq!(
            suggest_target(&source, &local, &never),
            ProjectTarget::Existing(ProjectId::new("same-repo"))
        );
        assert_eq!(
            suggest_target(&source, &local[..1], &never),
            ProjectTarget::Existing(ProjectId::new("same-folder"))
        );
        assert_eq!(
            suggest_target(&source, &[], &|_| true),
            ProjectTarget::Create {
                workspace_root: "/Users/a/app".into()
            }
        );
        assert_eq!(
            suggest_target(&source, &[], &never),
            ProjectTarget::Unmapped
        );
    }

    #[test]
    fn tasks_come_with_their_thread_and_archived_threads_only_when_asked() {
        let project = catalog_project("p", "/x", None);
        assert_eq!(listed_threads(&project, false), [ThreadId::new("t1")]);
        assert_eq!(listed_threads(&project, true).len(), 2);
        assert_eq!(
            with_children(&project, &[ThreadId::new("t1")]),
            [ThreadId::new("t1"), ThreadId::new("t1-task")]
        );
    }
}

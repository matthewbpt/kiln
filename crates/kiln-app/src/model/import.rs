//! The import wizard (ticket IMP1, spec: `fa800c2:docs/reference/import.md` §7): bring another T3
//! installation's projects, threads and settings into this app's own server.
//!
//! Pure state: the steps, what is picked, the dry-run summary and the client-settings mapping.
//! The backend does the reading and writing (`client/import.rs`); the view is
//! `ui/import_wizard.rs`.

use std::collections::BTreeSet;

use kiln_client::import::engine::{ImportReport, ThreadOutcome};
use kiln_client::import::plan::{ImportPlan, ProjectTarget, default_plan, listed_threads};
use kiln_client::import::sessions::is_tickable;
use kiln_protocol::ids::{ProjectId as WireProjectId, ThreadId as WireThreadId};
use kiln_protocol::import::{
    CatalogProject, CatalogThread, ImportCatalog, NoteKind, SessionStatus, SettingsReport,
    SourceKind,
};
use serde_json::Value;

use super::prefs::Preferences;

/// Where to import from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SourceRequest {
    /// A T3 data folder on this computer (`~/.t3/userdata`, or its base directory).
    Local { path: String, other_machine: bool },
    /// Another environment: a pairing link, or host + code.
    Remote {
        target: String,
        code: Option<String>,
    },
    /// The Claude Code and Codex CLI sessions on this computer (IMP2).
    Sessions { include_older: bool },
}

#[derive(Clone, Debug, PartialEq)]
pub enum ImportRequest {
    Load(SourceRequest),
    Run { plan: ImportPlan, settings: bool },
    Cancel,
}

/// A project of this app's server, as a mapping target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalProject {
    pub id: WireProjectId,
    pub title: String,
    pub workspace_root: String,
}

/// What the backend read from the source.
#[derive(Clone, Debug, PartialEq)]
pub struct LoadedSource {
    pub catalog: ImportCatalog,
    pub local_projects: Vec<LocalProject>,
    /// Threads this server already has (an earlier import).
    pub existing_threads: BTreeSet<WireThreadId>,
    /// What importing the source's server settings would do.
    pub server_settings: SettingsReport,
    /// The source's `client-settings.json` (local installs only).
    pub client_settings: Option<Value>,
    /// The source's `defaultModelSelection`.
    pub default_model: Option<Value>,
    /// Folders that exist on this computer, for the suggested targets.
    pub existing_folders: BTreeSet<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FinishedImport {
    pub report: ImportReport,
    /// Server settings written, when settings were imported.
    pub server_settings: Option<SettingsReport>,
    pub client_settings: Option<Value>,
    pub default_model: Option<Value>,
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub enum ImportEvent {
    Loaded(Result<Box<LoadedSource>, String>),
    Progress {
        done: usize,
        total: usize,
        title: String,
    },
    Finished(Box<FinishedImport>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Source,
    Loading,
    Choose,
    Map,
    Review,
    Running,
    Done,
}

impl Step {
    /// The numbered steps the header shows ("Step 3 of 7").
    pub fn number(self) -> usize {
        match self {
            Step::Source => 1,
            Step::Loading => 2,
            Step::Choose => 3,
            Step::Map => 4,
            Step::Review => 5,
            Step::Running => 6,
            Step::Done => 7,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Step::Source => "Choose a source",
            Step::Loading => "Reading the source",
            Step::Choose => "Choose what to import",
            Step::Map => "Choose project folders",
            Step::Review => "Review",
            Step::Running => "Importing",
            Step::Done => "Done",
        }
    }
}

/// The first step's choices.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Local,
    Remote,
    Sessions,
}

/// A session can be ticked when it is new, or changed since it was imported without running here.
pub fn session_tickable(thread: &CatalogThread) -> bool {
    thread
        .session
        .as_ref()
        .is_none_or(|s| is_tickable(s.status))
}

/// One line of the dry-run summary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SummaryLine {
    pub title: String,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ImportWizard {
    pub step: Step,
    pub remote: bool,
    /// The source is the CLI sessions on this computer (IMP2); `remote` is then `false`.
    pub sessions: bool,
    /// Sessions another app started (Kiln, T3 Code, an SDK program) are listed too.
    pub include_app_sessions: bool,
    /// Sessions older than 30 days are read too.
    pub include_older: bool,
    pub other_machine: bool,
    pub error: Option<String>,
    pub loaded: Option<LoadedSource>,
    /// The selection and targets, every project of the source in catalog order.
    pub plan: Option<ImportPlan>,
    /// Projects unticked in "Choose".
    pub excluded: BTreeSet<WireProjectId>,
    pub include_archived: bool,
    pub import_settings: bool,
    pub progress: Option<(usize, usize, String)>,
    pub finished: Option<FinishedImport>,
}

impl ImportWizard {
    pub fn new(remote: bool) -> Self {
        Self {
            step: Step::Source,
            remote,
            sessions: false,
            include_app_sessions: false,
            include_older: false,
            other_machine: false,
            error: None,
            loaded: None,
            plan: None,
            excluded: BTreeSet::new(),
            include_archived: false,
            import_settings: true,
            progress: None,
            finished: None,
        }
    }

    /// "Continue" on the source step.
    pub fn load(&mut self, path: &str, target: &str, code: &str) -> Option<ImportRequest> {
        let request = if self.sessions {
            SourceRequest::Sessions {
                include_older: self.include_older,
            }
        } else if self.remote {
            let target = target.trim();
            if target.is_empty() {
                self.error = Some("Paste a pairing link, or enter a host and a code.".into());
                return None;
            }
            let code = code.trim();
            SourceRequest::Remote {
                target: target.to_owned(),
                code: (!code.is_empty()).then(|| code.to_owned()),
            }
        } else {
            let path = path.trim();
            if path.is_empty() {
                self.error = Some("Choose the T3 Code data folder.".into());
                return None;
            }
            SourceRequest::Local {
                path: path.to_owned(),
                other_machine: self.other_machine,
            }
        };
        self.error = None;
        self.step = Step::Loading;
        Some(ImportRequest::Load(request))
    }

    pub fn apply(&mut self, event: ImportEvent) {
        match event {
            ImportEvent::Loaded(Ok(loaded)) => {
                let local: Vec<kiln_protocol::orchestration::ProjectShell> = Vec::new();
                let folders = loaded.existing_folders.clone();
                let mut plan = default_plan(&loaded.catalog, &local, false, &|path| {
                    folders.contains(path)
                });
                // Matching by the projects this server has (id, then folder).
                for (project_plan, project) in
                    plan.projects.iter_mut().zip(&loaded.catalog.projects)
                {
                    if let Some(found) = loaded
                        .local_projects
                        .iter()
                        .find(|p| p.id == project.id)
                        .or_else(|| {
                            loaded
                                .local_projects
                                .iter()
                                .find(|p| p.workspace_root == project.workspace_root)
                        })
                    {
                        project_plan.target = ProjectTarget::Existing(found.id.clone());
                    }
                }
                // A reload (older sessions switched on) keeps what was ticked and is still there.
                let previous: BTreeSet<WireThreadId> = self
                    .plan
                    .iter()
                    .flat_map(|p| p.projects.iter())
                    .flat_map(|p| p.thread_ids.iter().cloned())
                    .collect();
                if loaded.catalog.kind == SourceKind::Sessions {
                    for (project_plan, project) in
                        plan.projects.iter_mut().zip(&loaded.catalog.projects)
                    {
                        project_plan.thread_ids = project
                            .threads
                            .iter()
                            .filter(|t| previous.contains(&t.id))
                            .filter(|t| self.session_listed(t) && session_tickable(t))
                            .map(|t| t.id.clone())
                            .collect();
                    }
                }
                self.plan = Some(plan);
                self.loaded = Some(*loaded);
                self.error = None;
                self.step = Step::Choose;
            }
            ImportEvent::Loaded(Err(message)) => {
                self.error = Some(message);
                self.step = Step::Source;
            }
            ImportEvent::Progress { done, total, title } => {
                self.progress = Some((done, total, title));
            }
            ImportEvent::Finished(finished) => {
                self.error = finished.error.clone();
                self.finished = Some(*finished);
                self.step = Step::Done;
            }
        }
    }

    fn catalog_project(
        &self,
        id: &WireProjectId,
    ) -> Option<&kiln_protocol::import::CatalogProject> {
        self.loaded
            .as_ref()?
            .catalog
            .projects
            .iter()
            .find(|p| &p.id == id)
    }

    /// Switches the source on the first step.
    pub fn choose_source(&mut self, source: Source) {
        self.remote = source == Source::Remote;
        self.sessions = source == Source::Sessions;
        self.import_settings = source != Source::Sessions;
        self.error = None;
    }

    /// Whether the session shows in "Choose": the user's own, or any when the box is ticked.
    pub fn session_listed(&self, thread: &CatalogThread) -> bool {
        self.include_app_sessions || thread.session.as_ref().is_none_or(|s| !s.started_by_app)
    }

    /// The sessions of `project` that show, newest first.
    pub fn listed_sessions<'a>(&self, project: &'a CatalogProject) -> Vec<&'a CatalogThread> {
        project
            .threads
            .iter()
            .filter(|t| self.session_listed(t))
            .collect()
    }

    fn tickable_sessions(&self, project: &WireProjectId) -> Vec<WireThreadId> {
        self.catalog_project(project)
            .map(|p| {
                self.listed_sessions(p)
                    .into_iter()
                    .filter(|t| session_tickable(t))
                    .map(|t| t.id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Whether every session of the folder that can be ticked is.
    pub fn is_folder_picked(&self, project: &WireProjectId) -> bool {
        let tickable = self.tickable_sessions(project);
        !tickable.is_empty() && tickable.iter().all(|t| self.is_thread_picked(project, t))
    }

    /// Ticks a whole folder, or clears it when it is all ticked.
    pub fn toggle_folder(&mut self, project: &WireProjectId) {
        let wanted = if self.is_folder_picked(project) {
            Vec::new()
        } else {
            self.tickable_sessions(project)
        };
        if let Some(plan) = self.project_plan_mut(project) {
            plan.thread_ids = wanted;
        }
    }

    fn all_projects(&self) -> Vec<WireProjectId> {
        self.loaded
            .iter()
            .flat_map(|l| l.catalog.projects.iter().map(|p| p.id.clone()))
            .collect()
    }

    pub fn is_everything_picked(&self) -> bool {
        let projects = self.all_projects();
        projects
            .iter()
            .any(|p| !self.tickable_sessions(p).is_empty())
            && projects
                .iter()
                .all(|p| self.tickable_sessions(p).is_empty() || self.is_folder_picked(p))
    }

    /// "Select all", or "Clear" when everything that can be ticked already is.
    pub fn toggle_select_all(&mut self) {
        let clear = self.is_everything_picked();
        for project in self.all_projects() {
            let wanted = if clear {
                Vec::new()
            } else {
                self.tickable_sessions(&project)
            };
            if let Some(plan) = self.project_plan_mut(&project) {
                plan.thread_ids = wanted;
            }
        }
    }

    /// Sessions another app started show (or hide, and are unticked).
    pub fn set_include_app_sessions(&mut self, include: bool) {
        self.include_app_sessions = include;
        for project in self.all_projects() {
            let keep: Vec<WireThreadId> = self
                .catalog_project(&project)
                .map(|p| {
                    self.listed_sessions(p)
                        .into_iter()
                        .map(|t| t.id.clone())
                        .collect()
                })
                .unwrap_or_default();
            if let Some(plan) = self.project_plan_mut(&project) {
                plan.thread_ids.retain(|t| keep.contains(t));
            }
        }
    }

    /// Reads sessions older than 30 days too, or not: the list is read again.
    pub fn set_include_older(&mut self, include: bool) -> Option<ImportRequest> {
        self.include_older = include;
        self.step = Step::Loading;
        Some(ImportRequest::Load(SourceRequest::Sessions {
            include_older: include,
        }))
    }

    pub fn is_included(&self, project: &WireProjectId) -> bool {
        !self.excluded.contains(project)
    }

    pub fn toggle_project(&mut self, project: &WireProjectId) {
        if !self.excluded.remove(project) {
            self.excluded.insert(project.clone());
        }
    }

    pub fn is_thread_picked(&self, project: &WireProjectId, thread: &WireThreadId) -> bool {
        self.project_plan(project)
            .is_some_and(|p| p.thread_ids.contains(thread))
    }

    pub fn toggle_thread(&mut self, project: &WireProjectId, thread: &WireThreadId) {
        // An imported session is not ticked again.
        if self.sessions
            && self
                .catalog_project(project)
                .and_then(|p| p.threads.iter().find(|t| &t.id == thread))
                .is_some_and(|t| !session_tickable(t))
        {
            return;
        }
        if let Some(plan) = self.project_plan_mut(project) {
            if let Some(index) = plan.thread_ids.iter().position(|t| t == thread) {
                plan.thread_ids.remove(index);
            } else {
                plan.thread_ids.push(thread.clone());
            }
        }
    }

    /// Picks every listed thread again, with or without the archived ones.
    pub fn set_include_archived(&mut self, include: bool) {
        self.include_archived = include;
        let Some(loaded) = &self.loaded else { return };
        let lists: Vec<_> = loaded
            .catalog
            .projects
            .iter()
            .map(|p| (p.id.clone(), listed_threads(p, include)))
            .collect();
        for (id, threads) in lists {
            if let Some(plan) = self.project_plan_mut(&id) {
                plan.thread_ids = threads;
            }
        }
    }

    pub fn set_target(&mut self, project: &WireProjectId, target: ProjectTarget) {
        if let Some(plan) = self.project_plan_mut(project) {
            plan.target = target;
        }
    }

    pub fn target(&self, project: &WireProjectId) -> Option<&ProjectTarget> {
        self.project_plan(project).map(|p| &p.target)
    }

    fn project_plan(
        &self,
        project: &WireProjectId,
    ) -> Option<&kiln_client::import::plan::ProjectPlan> {
        self.plan
            .as_ref()?
            .projects
            .iter()
            .find(|p| &p.source_project == project)
    }

    fn project_plan_mut(
        &mut self,
        project: &WireProjectId,
    ) -> Option<&mut kiln_client::import::plan::ProjectPlan> {
        self.plan
            .as_mut()?
            .projects
            .iter_mut()
            .find(|p| &p.source_project == project)
    }

    /// The projects that will be imported (ticked, with threads), in catalog order.
    pub fn chosen_projects(&self) -> Vec<WireProjectId> {
        self.plan
            .iter()
            .flat_map(|plan| plan.projects.iter())
            .filter(|p| self.is_included(&p.source_project) && !p.thread_ids.is_empty())
            .map(|p| p.source_project.clone())
            .collect()
    }

    /// The plan to run: unticked projects skipped.
    pub fn run_plan(&self) -> Option<ImportPlan> {
        let mut plan = self.plan.clone()?;
        let chosen = self.chosen_projects();
        for project in &mut plan.projects {
            if !chosen.contains(&project.source_project) {
                project.target = ProjectTarget::Skip;
            }
        }
        Some(plan)
    }

    /// Why "Continue" is not possible yet, if it is not.
    pub fn blocked(&self) -> Option<String> {
        match self.step {
            Step::Choose if self.sessions => self
                .chosen_projects()
                .is_empty()
                .then(|| "Pick at least one session.".into()),
            Step::Choose => (self.chosen_projects().is_empty() && !self.import_settings)
                .then(|| "Pick at least one thread, or settings.".into()),
            Step::Map => {
                let undecided: Vec<String> = self
                    .chosen_projects()
                    .iter()
                    .filter(|id| self.target(id) == Some(&ProjectTarget::Unmapped))
                    .filter_map(|id| Some(self.catalog_project(id)?.title.clone()))
                    .collect();
                (!undecided.is_empty())
                    .then(|| format!("Choose a folder (or skip) for: {}", undecided.join(", ")))
            }
            _ => None,
        }
    }

    /// "Continue": the next step, and the request that starts the import on the last one.
    pub fn advance(&mut self) -> Option<ImportRequest> {
        if self.blocked().is_some() {
            return None;
        }
        match self.step {
            Step::Choose => {
                self.step = if self.chosen_projects().is_empty() {
                    Step::Review
                } else {
                    Step::Map
                };
            }
            Step::Map => self.step = Step::Review,
            Step::Review => {
                let plan = self.run_plan()?;
                self.step = Step::Running;
                self.progress = None;
                return Some(ImportRequest::Run {
                    plan,
                    settings: self.import_settings,
                });
            }
            _ => {}
        }
        None
    }

    pub fn back(&mut self) {
        self.step = match self.step {
            Step::Choose | Step::Loading => Step::Source,
            Step::Map => Step::Choose,
            Step::Review if self.chosen_projects().is_empty() => Step::Choose,
            Step::Review => Step::Map,
            other => other,
        };
    }

    /// The dry run: what "Import" will do.
    pub fn summary(&self, prefs: &Preferences) -> Vec<SummaryLine> {
        let mut lines = Vec::new();
        let Some(loaded) = &self.loaded else {
            return lines;
        };
        for id in self.chosen_projects() {
            let (Some(project), Some(plan)) = (self.catalog_project(&id), self.project_plan(&id))
            else {
                continue;
            };
            let ids = kiln_client::import::plan::with_children(project, &plan.thread_ids);
            if self.sessions {
                let updates = project
                    .threads
                    .iter()
                    .filter(|t| ids.contains(&t.id))
                    .filter(|t| {
                        t.session
                            .as_ref()
                            .is_some_and(|s| s.status == SessionStatus::Changed)
                    })
                    .count();
                let target = match &plan.target {
                    ProjectTarget::Existing(local) => format!(
                        "into \"{}\"",
                        loaded
                            .local_projects
                            .iter()
                            .find(|p| &p.id == local)
                            .map_or(local.as_str(), |p| p.title.as_str())
                    ),
                    ProjectTarget::Create { workspace_root } => {
                        format!("new project at {workspace_root}")
                    }
                    ProjectTarget::Unmapped | ProjectTarget::Skip => "skipped".into(),
                };
                let mut detail = format!("{} session(s), {target}", ids.len());
                if updates > 0 {
                    detail.push_str(&format!("; {updates} already imported, updated"));
                }
                lines.push(SummaryLine {
                    title: project.title.clone(),
                    detail,
                });
                continue;
            }
            let existing = ids
                .iter()
                .filter(|t| loaded.existing_threads.contains(*t))
                .count();
            let target = match &plan.target {
                ProjectTarget::Existing(local) => format!(
                    "into \"{}\"",
                    loaded
                        .local_projects
                        .iter()
                        .find(|p| &p.id == local)
                        .map_or(local.as_str(), |p| p.title.as_str())
                ),
                ProjectTarget::Create { workspace_root } => {
                    format!("new project at {workspace_root}")
                }
                ProjectTarget::Unmapped | ProjectTarget::Skip => "skipped".into(),
            };
            let mut detail = format!("{} thread(s), {target}", ids.len() - existing);
            if existing > 0 {
                detail.push_str(&format!("; {existing} already here, left as they are"));
            }
            lines.push(SummaryLine {
                title: project.title.clone(),
                detail,
            });
        }
        if self.sessions && !self.chosen_projects().is_empty() {
            lines.push(SummaryLine {
                title: "Before you continue a session here".into(),
                detail: "Close a session in the terminal before continuing it here.".into(),
            });
        }
        if !loaded.catalog.same_machine && !self.chosen_projects().is_empty() {
            lines.push(SummaryLine {
                title: "From another computer".into(),
                detail: "provider sessions, checkpoints and worktrees stay there; a continued thread starts a fresh session that is given its transcript".into(),
            });
        }
        if self.import_settings {
            let (_, client) = client_settings(
                prefs,
                loaded.client_settings.as_ref(),
                loaded.default_model.as_ref(),
            );
            let mut applied: Vec<&str> = Vec::new();
            for line in loaded.server_settings.applied.iter().chain(&client.applied) {
                // The default model is in both reports.
                if !applied.contains(&line.key.as_str()) {
                    applied.push(line.key.as_str());
                }
            }
            let skipped: Vec<&str> = loaded
                .server_settings
                .skipped
                .iter()
                .chain(&client.skipped)
                .map(|l| l.key.as_str())
                .collect();
            lines.push(SummaryLine {
                title: "Settings".into(),
                detail: if applied.is_empty() {
                    "nothing that maps".into()
                } else {
                    applied.join(", ")
                },
            });
            if !skipped.is_empty() {
                lines.push(SummaryLine {
                    title: "Settings with no equivalent here".into(),
                    detail: skipped.join(", "),
                });
            }
        }
        lines
    }

    /// The result report, as lines.
    pub fn result_lines(&self) -> Vec<SummaryLine> {
        let Some(finished) = &self.finished else {
            return Vec::new();
        };
        let report = &finished.report;
        let mut lines = vec![SummaryLine {
            title: "Threads".into(),
            detail: format!(
                "{} imported, {} updated, {} already here, {} failed",
                report.count(|o| *o == ThreadOutcome::Imported),
                report.count(|o| *o == ThreadOutcome::Updated),
                report.count(|o| *o == ThreadOutcome::Skipped),
                report.count(|o| matches!(o, ThreadOutcome::Failed(_))),
            ),
        }];
        if !report.projects_created.is_empty() {
            lines.push(SummaryLine {
                title: "Projects added".into(),
                detail: report.projects_created.join(", "),
            });
        }
        for (project, reason) in &report.projects_failed {
            lines.push(SummaryLine {
                title: format!("{project}: not imported"),
                detail: reason.clone(),
            });
        }
        for thread in &report.threads {
            if let ThreadOutcome::Failed(reason) = &thread.outcome {
                lines.push(SummaryLine {
                    title: format!("{}: failed", thread.title),
                    detail: reason.clone(),
                });
            }
        }
        for (kind, label) in [
            (NoteKind::WorktreeDropped, "Worktrees not on this computer"),
            (NoteKind::CheckpointsDropped, "Checkpoints left behind"),
            (NoteKind::NativeSessionDropped, "Fresh provider sessions"),
            (NoteKind::RunsInterrupted, "Unfinished turns closed"),
            (NoteKind::HistoryTruncated, "Long conversations cut down"),
        ] {
            let count = report.notes.iter().filter(|n| n.kind == kind).count();
            if count > 0 {
                lines.push(SummaryLine {
                    title: label.into(),
                    detail: format!("{count} thread(s)"),
                });
            }
        }
        if report.attachments_copied > 0 || !report.attachments_missing.is_empty() {
            lines.push(SummaryLine {
                title: "Attachments".into(),
                detail: format!(
                    "{} copied, {} missing at the source",
                    report.attachments_copied,
                    report.attachments_missing.len()
                ),
            });
        }
        if let Some(settings) = &finished.server_settings {
            lines.push(SummaryLine {
                title: "Server settings".into(),
                detail: format!(
                    "{} applied, {} with no equivalent",
                    settings.applied.len(),
                    settings.skipped.len()
                ),
            });
        }
        if report.cancelled {
            lines.push(SummaryLine {
                title: "Cancelled".into(),
                detail: "the rest was not imported; importing again picks up where this stopped"
                    .into(),
            });
        }
        lines
    }
}

/// The client-settings keys that have an equivalent here (`Preferences` reads them by T3's names).
const CLIENT_KEYS: &[&str] = &[
    "confirmThreadArchive",
    "confirmThreadDelete",
    "confirmThreadUnpin",
    "notificationMode",
    "inAppNotificationsEnabled",
    "followUpBehavior",
    "sidebarListMode",
];

/// `prefs` with the source's client settings (and default model) applied, and what was applied
/// or skipped. Pure.
pub fn client_settings(
    prefs: &Preferences,
    client: Option<&Value>,
    default_model: Option<&Value>,
) -> (Preferences, SettingsReport) {
    let mut report = SettingsReport::default();
    let mut merged = prefs.to_json();
    if let Some(Value::Object(source)) = client {
        for (key, value) in source {
            if CLIENT_KEYS.contains(&key.as_str()) {
                merged[key.as_str()] = value.clone();
                report.applied(key, "same setting here");
            } else {
                report.skipped(key, "no equivalent in this app");
            }
        }
    }
    if let Some(model) = default_model {
        merged["defaultModel"] = model.clone();
        report.applied("defaultModelSelection", "default model");
    }
    (Preferences::from_json(&merged), report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn loaded() -> LoadedSource {
        let catalog: ImportCatalog = serde_json::from_value(json!({
            "kind": "remote", "label": "laptop", "sourceId": "env-1", "sameMachine": false,
            "projects": [
                {"id": "p1", "title": "App", "workspaceRoot": "/Users/a/app", "threads": [
                    {"id": "t1", "title": "one", "archived": false, "updatedAt": "2", "rootThreadId": "t1", "isChild": false},
                    {"id": "t1-task", "title": "task", "archived": false, "updatedAt": "2", "rootThreadId": "t1", "isChild": true},
                    {"id": "t2", "title": "old", "archived": true, "updatedAt": "1", "rootThreadId": "t2", "isChild": false},
                ]},
                {"id": "p2", "title": "Lib", "workspaceRoot": "/Users/a/lib", "threads": [
                    {"id": "t3", "title": "three", "archived": false, "updatedAt": "3", "rootThreadId": "t3", "isChild": false},
                ]},
            ],
        }))
        .unwrap();
        LoadedSource {
            catalog,
            local_projects: vec![LocalProject {
                id: WireProjectId::new("mine"),
                title: "My lib".into(),
                workspace_root: "/Users/a/lib".into(),
            }],
            existing_threads: [WireThreadId::new("t3")].into(),
            server_settings: SettingsReport::default(),
            client_settings: Some(json!({"confirmThreadDelete": false, "fontSizeCode": 13})),
            default_model: None,
            existing_folders: BTreeSet::new(),
        }
    }

    #[test]
    fn the_wizard_walks_from_source_to_running_with_a_plan() {
        let mut wizard = ImportWizard::new(true);
        assert!(wizard.load("", "", "").is_none());
        assert!(wizard.error.is_some());
        let request = wizard.load("", "https://laptop/pair#token=X", "").unwrap();
        assert!(matches!(
            request,
            ImportRequest::Load(SourceRequest::Remote { .. })
        ));
        assert_eq!(wizard.step, Step::Loading);

        wizard.apply(ImportEvent::Loaded(Ok(Box::new(loaded()))));
        assert_eq!(wizard.step, Step::Choose);
        let p1 = WireProjectId::new("p1");
        let p2 = WireProjectId::new("p2");
        // Not archived, tasks implied by their thread.
        assert!(wizard.is_thread_picked(&p1, &WireThreadId::new("t1")));
        assert!(!wizard.is_thread_picked(&p1, &WireThreadId::new("t2")));
        wizard.set_include_archived(true);
        assert!(wizard.is_thread_picked(&p1, &WireThreadId::new("t2")));
        // The project on the same folder here is the target.
        assert_eq!(
            wizard.target(&p2),
            Some(&ProjectTarget::Existing(WireProjectId::new("mine")))
        );

        wizard.advance();
        assert_eq!(wizard.step, Step::Map);
        // The other one has no folder here yet.
        assert!(wizard.blocked().unwrap().contains("App"));
        assert!(wizard.advance().is_none());
        wizard.toggle_project(&p1);
        assert!(wizard.blocked().is_none());
        wizard.advance();
        assert_eq!(wizard.step, Step::Review);

        let summary = wizard.summary(&Preferences::default());
        let lib = summary.iter().find(|l| l.title == "Lib").unwrap();
        assert!(lib.detail.contains("into \"My lib\""), "{lib:?}");
        assert!(lib.detail.contains("1 already here"), "{lib:?}");
        let skipped = summary
            .iter()
            .find(|l| l.title.starts_with("Settings with no"))
            .unwrap();
        assert!(skipped.detail.contains("fontSizeCode"));

        let Some(ImportRequest::Run { plan, settings }) = wizard.advance() else {
            panic!("the last step starts the import");
        };
        assert!(settings);
        assert_eq!(plan.projects[0].target, ProjectTarget::Skip);
        assert_eq!(wizard.step, Step::Running);
    }

    fn sessions_loaded() -> LoadedSource {
        let session = |id: &str, title: &str, by_app: bool, status: &str| {
            json!({"id": format!("import:claudeAgent:{id}"), "title": title, "archived": false,
                   "updatedAt": "2026-12-01T09:00:00.000Z",
                   "rootThreadId": format!("import:claudeAgent:{id}"), "isChild": false,
                   "session": {"provider": "claudeAgent", "folder": "/work/app",
                               "startedByApp": by_app, "status": status}})
        };
        let catalog: ImportCatalog = serde_json::from_value(json!({
            "kind": "sessions", "label": "Claude Code and Codex sessions",
            "sourceId": "cli-sessions", "sameMachine": true,
            "projects": [
                {"id": "app", "title": "app", "workspaceRoot": "/work/app", "threads": [
                    session("a", "Mine", false, "new"),
                    session("b", "Made by an app", true, "new"),
                    session("c", "Already here", false, "imported"),
                ]},
                {"id": "notes", "title": "notes", "workspaceRoot": "/notes", "threads": [
                    session("d", "Grown", false, "changed"),
                ]},
            ],
        }))
        .unwrap();
        LoadedSource {
            catalog,
            local_projects: vec![LocalProject {
                id: WireProjectId::new("mine"),
                title: "My app".into(),
                workspace_root: "/work/app".into(),
            }],
            existing_threads: [WireThreadId::new("import:claudeAgent:c")].into(),
            server_settings: SettingsReport::default(),
            client_settings: None,
            default_model: None,
            existing_folders: ["/notes".to_owned()].into(),
        }
    }

    #[test]
    fn the_sessions_source_lists_the_users_own_sessions_and_ticks_nothing_to_start_with() {
        let mut wizard = ImportWizard::new(false);
        wizard.choose_source(Source::Sessions);
        assert!(
            !wizard.import_settings,
            "settings do not come from sessions"
        );
        // There is nothing to type.
        let request = wizard.load("", "", "").unwrap();
        assert_eq!(
            request,
            ImportRequest::Load(SourceRequest::Sessions {
                include_older: false
            })
        );
        wizard.apply(ImportEvent::Loaded(Ok(Box::new(sessions_loaded()))));
        assert_eq!(wizard.step, Step::Choose);
        let (app, notes) = (WireProjectId::new("app"), WireProjectId::new("notes"));
        let id = |s: &str| WireThreadId::new(format!("import:claudeAgent:{s}"));
        assert!(wizard.chosen_projects().is_empty());
        assert_eq!(
            wizard.blocked().as_deref(),
            Some("Pick at least one session.")
        );
        // Sessions an app started are hidden until asked for.
        let listed = |w: &ImportWizard| -> Vec<String> {
            let project = w.loaded.as_ref().unwrap().catalog.projects[0].clone();
            w.listed_sessions(&project)
                .iter()
                .map(|t| t.title.clone())
                .collect()
        };
        assert_eq!(listed(&wizard), ["Mine", "Already here"]);
        wizard.set_include_app_sessions(true);
        assert_eq!(listed(&wizard), ["Mine", "Made by an app", "Already here"]);

        // An imported session cannot be ticked; a folder ticks what can be.
        wizard.toggle_thread(&app, &id("c"));
        assert!(!wizard.is_thread_picked(&app, &id("c")));
        wizard.toggle_folder(&app);
        assert!(wizard.is_thread_picked(&app, &id("a")));
        assert!(wizard.is_thread_picked(&app, &id("b")));
        assert!(!wizard.is_thread_picked(&app, &id("c")));
        assert!(wizard.is_folder_picked(&app));
        // Hiding app sessions unticks the ones that disappear.
        wizard.set_include_app_sessions(false);
        assert!(!wizard.is_thread_picked(&app, &id("b")));
        assert!(wizard.is_thread_picked(&app, &id("a")));
        // Select all takes the changed one too; again clears.
        wizard.toggle_select_all();
        assert!(wizard.is_thread_picked(&notes, &id("d")));
        assert!(wizard.is_everything_picked());
        wizard.toggle_select_all();
        assert!(wizard.chosen_projects().is_empty());
        wizard.toggle_select_all();

        // The folder that is a project here is matched without asking.
        assert_eq!(
            wizard.target(&app),
            Some(&ProjectTarget::Existing(WireProjectId::new("mine")))
        );
        assert_eq!(
            wizard.target(&notes),
            Some(&ProjectTarget::Create {
                workspace_root: "/notes".into()
            })
        );
        wizard.advance();
        wizard.advance();
        assert_eq!(wizard.step, Step::Review);
        let summary = wizard.summary(&Preferences::default());
        let app_line = summary.iter().find(|l| l.title == "app").unwrap();
        assert_eq!(app_line.detail, "1 session(s), into \"My app\"");
        let notes_line = summary.iter().find(|l| l.title == "notes").unwrap();
        assert!(
            notes_line.detail.contains("1 already imported, updated"),
            "{notes_line:?}"
        );
        assert!(
            summary
                .iter()
                .any(|l| l.detail == "Close a session in the terminal before continuing it here.")
        );
        assert!(!summary.iter().any(|l| l.title.starts_with("Settings")));
        let Some(ImportRequest::Run { plan, settings }) = wizard.advance() else {
            panic!("the last step starts the import");
        };
        assert!(!settings);
        // A changed session updates its thread.
        assert!(plan.update_existing);
    }

    #[test]
    fn reading_older_sessions_keeps_what_was_ticked() {
        let mut wizard = ImportWizard::new(false);
        wizard.choose_source(Source::Sessions);
        wizard.load("", "", "");
        wizard.apply(ImportEvent::Loaded(Ok(Box::new(sessions_loaded()))));
        let app = WireProjectId::new("app");
        wizard.toggle_folder(&app);
        let request = wizard.set_include_older(true);
        assert_eq!(
            request,
            Some(ImportRequest::Load(SourceRequest::Sessions {
                include_older: true
            }))
        );
        assert_eq!(wizard.step, Step::Loading);
        wizard.apply(ImportEvent::Loaded(Ok(Box::new(sessions_loaded()))));
        assert!(wizard.is_thread_picked(&app, &WireThreadId::new("import:claudeAgent:a")));
    }

    #[test]
    fn client_settings_map_by_t3s_names_and_the_rest_is_listed() {
        let (prefs, report) = client_settings(
            &Preferences::default(),
            Some(&json!({"confirmThreadDelete": false, "glassOpacity": 80})),
            Some(&json!({"instanceId": "claudeAgent", "model": "claude-opus-5-5"})),
        );
        assert!(!prefs.confirmations.thread_delete);
        assert_eq!(prefs.default_model.unwrap().model, "claude-opus-5-5");
        assert_eq!(report.skipped[0].key, "glassOpacity");
        assert_eq!(report.applied.len(), 2);
    }
}

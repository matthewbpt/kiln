//! [`DemoBackend`]: an in-memory [`Backend`] with seeded demo data and a
//! scripted fake agent, used until the real `kiln-client` backend lands.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::runtime::Handle;
use tokio::task::JoinHandle;

use crate::backend::Backend;
use kiln_protocol::pull_request as wire;

use crate::model::pull_request_panel::{PullRequestAnswer, PullRequestMethod, PullRequestTarget};
use crate::model::*;

#[path = "demo/usage.rs"]
mod demo_usage;
mod files;

/// In-memory backend with seeded demo data and a scripted fake agent.
/// Async work runs on the tokio runtime behind `handle`.
/// The page the demo's `html_render` card shows: a one-series bar chart in T3's theme variables.
const DEMO_CHART_HTML: &str = r#"<!doctype html><html><head><style>
.chart{position:relative}
h3{margin:0 0 2px;font-size:14px;font-weight:600}
p.sub{margin:0 0 12px;color:var(--muted-foreground);font-size:12px}
.plot{position:relative;height:200px;display:flex;align-items:flex-end;gap:2px;border-bottom:1px solid var(--border)}
.grid{position:absolute;left:36px;right:0;border-top:1px solid var(--border);opacity:.6}
.grid span{position:absolute;right:100%;margin-right:6px;transform:translateY(-50%);font-size:11px;color:var(--muted-foreground)}
.bars{display:flex;align-items:flex-end;gap:8px;width:100%;height:100%;margin-left:36px}
.bar{flex:1;background:var(--chart-1);border-radius:4px 4px 0 0;position:relative}
.bar:hover{filter:brightness(1.15)}
.bar b{position:absolute;bottom:100%;left:50%;transform:translateX(-50%);margin-bottom:4px;font-size:11px;font-weight:600;white-space:nowrap}
.labels{display:flex;gap:8px;margin-left:36px;margin-top:6px}
.labels span{flex:1;text-align:center;font-size:11px;color:var(--muted-foreground)}
</style></head><body><div class="chart">
<h3>Weekly test runs</h3><p class="sub">Workspace test runs per week, last 8 weeks</p>
<div class="plot" id="plot"></div><div class="labels" id="labels"></div>
</div><script>
const data=[["W1",42],["W2",55],["W3",48],["W4",71],["W5",66],["W6",83],["W7",79],["W8",97]];
const max=100,plot=document.getElementById("plot"),labels=document.getElementById("labels");
for(const v of [0,25,50,75,100]){const g=document.createElement("div");g.className="grid";g.style.bottom=(v/max*100)+"%";g.innerHTML="<span>"+v+"</span>";plot.appendChild(g);}
const bars=document.createElement("div");bars.className="bars";plot.appendChild(bars);
data.forEach(([w,v],i)=>{const b=document.createElement("div");b.className="bar";b.style.height=(v/max*100)+"%";b.title=w+": "+v+" runs";if(i===data.length-1)b.innerHTML="<b>"+v+"</b>";bars.appendChild(b);const l=document.createElement("span");l.textContent=w;labels.appendChild(l);});
</script></body></html>"#;

pub struct DemoBackend {
    handle: Handle,
    inner: Arc<Mutex<DemoInner>>,
}

#[derive(Default)]
struct DemoInner {
    subscribers: Vec<async_channel::Sender<Update>>,
    snapshot: Snapshot,
    turns: HashMap<ThreadId, JoinHandle<()>>,
    /// Approvals the fake agent is blocked on, with the turn's prompt.
    blocked: HashMap<RequestId, (ThreadId, String)>,
    /// Messages waiting behind each thread's running turn.
    queues: HashMap<ThreadId, Vec<QueuedMessage>>,
    next_id: u64,
    /// How far each thread's pretend repository has come: 0 changes not committed, 1 committed,
    /// 2 pushed, 3 with a pull request.
    git_stage: HashMap<ThreadId, u8>,
    /// Each pretend machine's scheduled tasks.
    scheduled: std::collections::BTreeMap<EnvironmentId, Vec<crate::model::ScheduledTask>>,
    /// The pretend server's `linkedEnvironmentsEnabled` (Settings → Labs).
    linked_environments: bool,
    /// The pretend server's usage-limit settings (Settings → Threads).
    limit_recovery: crate::model::LimitRecoverySettings,
    /// Whether the pretend server makes worktrees with worktrunk (Settings → Threads).
    worktrunk: bool,
}

/// The tasks a demo machine starts with: one of each kind of trigger and each way a run ends.
fn demo_scheduled_tasks(now: chrono::DateTime<Utc>) -> Vec<crate::model::ScheduledTask> {
    use crate::model::{LastRun, ScheduledTask, TaskSchedule, TaskWorkspace, ThreadMode};
    let model = crate::model::ModelSelection::new(
        crate::model::ProviderKind::ClaudeAgent,
        "claude-sonnet-5-5",
    );
    let wire = serde_json::json!({"instanceId": "claudeAgent", "model": "claude-sonnet-5-5"});
    let base = |id: &str, title: &str, prompt: &str, schedule: TaskSchedule| ScheduledTask {
        id: format!("scheduled-task:{id}"),
        title: title.into(),
        prompt: prompt.into(),
        enabled: true,
        schedule,
        project_id: ProjectId::new("p-kiln"),
        thread_id: None,
        thread_mode: ThreadMode::NewThread,
        workspace: TaskWorkspace::Root,
        model: model.clone(),
        model_wire: wire.clone(),
        runtime_mode: "full-access".into(),
        interaction_mode: "default".into(),
        last_run: LastRun::Never,
        last_run_error: None,
        next_run_at: None,
        last_run_at: None,
        run_count: 0,
        blocked_by_policy: None,
    };
    let mut morning = base(
        "morning",
        "Morning triage",
        "Summarise the issues opened overnight and flag anything urgent.",
        TaskSchedule::FixedTime {
            time_of_day: "09:00".into(),
            weekdays: vec![1, 2, 3, 4, 5],
        },
    );
    morning.next_run_at = Some(now + chrono::Duration::hours(14));
    morning.last_run = LastRun::Succeeded;
    morning.last_run_at = Some(now - chrono::Duration::hours(10));
    morning.run_count = 12;
    let mut deps = base(
        "deps",
        "Check dependency updates",
        "Look for outdated crates and open a PR for any safe upgrade.",
        TaskSchedule::Interval {
            every_ms: 6 * 3_600_000,
        },
    );
    deps.thread_mode = ThreadMode::Continue;
    deps.thread_id = Some(ThreadId::new("t-sidebar"));
    deps.next_run_at = Some(now + chrono::Duration::minutes(95));
    deps.last_run = LastRun::Failed;
    deps.last_run_error = Some("The run failed.".into());
    deps.last_run_at = Some(now - chrono::Duration::hours(4));
    deps.run_count = 31;
    let mut release = base(
        "release",
        "Release checklist",
        "Run the release checklist and report what is left.",
        TaskSchedule::Once {
            run_at: now + chrono::Duration::days(3),
        },
    );
    release.next_run_at = Some(now + chrono::Duration::days(3));
    let mut backups = base(
        "backups",
        "Weekly backup audit",
        "Verify last week's backups restored cleanly.",
        TaskSchedule::FixedTime {
            time_of_day: "07:30".into(),
            weekdays: vec![0],
        },
    );
    backups.enabled = false;
    let mut hook = base(
        "hook",
        "Review new pull requests",
        "A pull request was opened: {{body.pull_request.title}}. Review it.",
        TaskSchedule::Webhook,
    );
    hook.last_run = LastRun::Succeeded;
    hook.last_run_at = Some(now - chrono::Duration::minutes(40));
    hook.run_count = 7;
    vec![morning, deps, release, backups, hook]
}

/// The pretend repository of a demo thread, at `stage`.
fn demo_git_status(stage: u8) -> GitStatus {
    let file = |path: &str, insertions, deletions| GitFile {
        path: path.to_owned(),
        insertions,
        deletions,
    };
    GitStatus {
        is_repo: true,
        has_primary_remote: true,
        github: true,
        branch: Some("feature/git-actions".into()),
        files: if stage == 0 {
            vec![
                file("crates/kiln-app/src/ui/git_actions.rs", 214, 0),
                file("crates/kiln-server/src/git_actions/mod.rs", 96, 12),
                file("docs/reference/git-actions.md", 41, 0),
            ]
        } else {
            vec![]
        },
        insertions: if stage == 0 { 351 } else { 0 },
        deletions: if stage == 0 { 12 } else { 0 },
        has_upstream: stage >= 2,
        ahead: u64::from(stage == 1),
        behind: 0,
        ahead_of_default: u64::from(stage >= 1),
        pr: (stage >= 3).then(|| GitPullRequest {
            number: 42,
            title: "Git actions in the thread header".into(),
            url: "https://github.com/acme/app/pull/42".into(),
            open: true,
        }),
        changes_base: Some("origin/main".into()),
        changes_insertions: 351,
        changes_deletions: 12,
        ..GitStatus::default()
    }
}

impl DemoInner {
    fn scheduled_update(&self, environment_id: &EnvironmentId) -> Update {
        Update::ScheduledTasksChanged {
            environment_id: environment_id.clone(),
            tasks: crate::model::EnvironmentTasks {
                loaded: true,
                tasks: self
                    .scheduled
                    .get(environment_id)
                    .cloned()
                    .unwrap_or_default(),
                time_zone: Some("Europe/Berlin".into()),
                error: None,
            },
        }
    }

    fn scheduled_task(
        &mut self,
        environment_id: &EnvironmentId,
        id: &str,
    ) -> Option<&mut crate::model::ScheduledTask> {
        let tasks = self.scheduled.get_mut(environment_id)?;
        tasks.iter_mut().find(|t| t.id == id)
    }

    fn finish_scheduled(
        &mut self,
        environment_id: &EnvironmentId,
        action: crate::model::TaskAction,
        result: Result<(), String>,
    ) {
        let update = self.scheduled_update(environment_id);
        self.broadcast(update);
        self.broadcast(Update::ScheduledTaskActionDone { action, result });
    }

    /// A save of the form: the same checks the server makes, on the fields the page lists.
    fn save_scheduled(
        &mut self,
        environment_id: &EnvironmentId,
        input: &serde_json::Value,
    ) -> Result<(), String> {
        use crate::model::{LastRun, TaskSchedule, TaskWorkspace, ThreadMode};
        let text = |key: &str| input[key].as_str().unwrap_or_default().to_owned();
        let schedule = match input["schedule"]["type"].as_str() {
            Some("interval") => TaskSchedule::Interval {
                every_ms: input["schedule"]["everyMs"].as_u64().unwrap_or(900_000),
            },
            Some("once") => TaskSchedule::Once {
                run_at: input["schedule"]["runAt"]
                    .as_str()
                    .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
                    .map(|t| t.with_timezone(&Utc))
                    .ok_or("Expected an ISO date and time with an offset.")?,
            },
            _ => TaskSchedule::FixedTime {
                time_of_day: input["schedule"]["timeOfDay"]
                    .as_str()
                    .unwrap_or("09:00")
                    .into(),
                weekdays: input["schedule"]["weekdays"]
                    .as_array()
                    .map(|days| {
                        days.iter()
                            .filter_map(|d| d.as_u64().map(|d| d as u8))
                            .collect()
                    })
                    .unwrap_or_default(),
            },
        };
        let existing = input["id"].as_str().map(str::to_owned);
        let tasks = self.scheduled.entry(environment_id.clone()).or_default();
        let enabled = input["enabled"].as_bool().unwrap_or(true);
        let model = &input["modelSelection"];
        let task = crate::model::ScheduledTask {
            id: existing
                .clone()
                .unwrap_or_else(|| format!("scheduled-task:demo-{}", tasks.len() + 1)),
            title: text("title"),
            prompt: text("prompt"),
            enabled,
            next_run_at: enabled.then(|| Utc::now() + chrono::Duration::minutes(15)),
            schedule,
            project_id: ProjectId::new(text("projectId")),
            thread_id: None,
            thread_mode: match input["threadMode"].as_str() {
                Some("continue") => ThreadMode::Continue,
                Some("fresh_session") => ThreadMode::FreshSession,
                _ => ThreadMode::NewThread,
            },
            workspace: TaskWorkspace::Root,
            model: crate::model::ModelSelection {
                provider: crate::model::ProviderKind::from_instance(
                    model["instanceId"].as_str().unwrap_or_default(),
                ),
                instance_id: model["instanceId"].as_str().unwrap_or_default().into(),
                model: model["model"].as_str().unwrap_or_default().into(),
                options: Vec::new(),
            },
            model_wire: model.clone(),
            runtime_mode: text("runtimeMode"),
            interaction_mode: text("interactionMode"),
            last_run: LastRun::Never,
            last_run_error: None,
            last_run_at: None,
            run_count: 0,
            blocked_by_policy: None,
        };
        match tasks.iter_mut().find(|t| Some(&t.id) == existing.as_ref()) {
            Some(slot) => {
                let (last_run, last_at, count) = (slot.last_run, slot.last_run_at, slot.run_count);
                *slot = crate::model::ScheduledTask {
                    last_run,
                    last_run_at: last_at,
                    run_count: count,
                    ..task
                };
            }
            None => tasks.insert(0, task),
        }
        Ok(())
    }

    fn broadcast(&mut self, update: Update) {
        self.record(&update);
        self.subscribers
            .retain(|tx| tx.try_send(update.clone()).is_ok());
    }

    /// Keeps the snapshot current so late subscribers see the same world.
    fn record(&mut self, update: &Update) {
        let s = &mut self.snapshot;
        match update {
            Update::ThreadUpserted(shell) => {
                match s.threads.iter_mut().find(|t| t.id == shell.id) {
                    Some(t) => *t = shell.clone(),
                    None => s.threads.push(shell.clone()),
                }
            }
            Update::ProjectUpserted(project) => {
                match s.projects.iter_mut().find(|p| p.id == project.id) {
                    Some(p) => *p = project.clone(),
                    None => s.projects.push(project.clone()),
                }
            }
            Update::ProjectRemoved(id) => {
                s.projects.retain(|p| &p.id != id);
                s.threads.retain(|t| &t.project_id != id);
            }
            Update::ThreadRemoved(id) => s.threads.retain(|t| &t.id != id),
            Update::ItemUpserted { thread_id, item } => {
                let items = transcript_mut(s, thread_id);
                match items.iter_mut().find(|i| i.id == item.id) {
                    Some(i) => *i = item.clone(),
                    None => items.push(item.clone()),
                }
            }
            Update::AssistantDelta {
                thread_id,
                item_id,
                delta,
            } => {
                if let Some(ItemKind::AssistantMessage { markdown, .. }) =
                    transcript_mut(s, thread_id)
                        .iter_mut()
                        .find(|i| &i.id == item_id)
                        .filter(|i| matches!(i.kind, ItemKind::AssistantMessage { .. }))
                        .map(|i| &mut Arc::make_mut(i).kind)
                {
                    markdown.push_str(delta);
                }
            }
            _ => {}
        }
    }

    fn id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}-{}", self.next_id)
    }

    fn shell(&self, id: &ThreadId) -> Option<ThreadShell> {
        self.snapshot.threads.iter().find(|t| &t.id == id).cloned()
    }

    /// Tells the view what is queued for `thread_id`.
    fn publish_queue(&mut self, thread_id: &ThreadId) {
        let messages = self.queues.get(thread_id).cloned().unwrap_or_default();
        let running = self.turns.contains_key(thread_id);
        self.broadcast(Update::QueueLoaded {
            thread_id: thread_id.clone(),
            queue: ThreadQueue {
                messages,
                can_promote: running,
                can_send_now: !running,
                ..ThreadQueue::default()
            },
        });
    }

    /// The next queued message starts: it joins the conversation and the thread works again.
    fn start_queued(&mut self, thread_id: &ThreadId, index: usize) -> Option<String> {
        let queued = {
            let queue = self.queues.get_mut(thread_id)?;
            (index < queue.len()).then(|| queue.remove(index))?
        };
        self.publish_queue(thread_id);
        self.broadcast(Update::ItemUpserted {
            thread_id: thread_id.clone(),
            item: Arc::new(TranscriptItem {
                turn: Default::default(),
                id: queued.message_id,
                created_at: Utc::now(),
                kind: ItemKind::UserMessage {
                    text: queued.text.clone(),
                    attachments: queued.attachments,
                    context: Vec::new(),
                },
            }),
        });
        self.set_session(thread_id, SessionStatus::Running);
        Some(queued.text)
    }

    fn set_session(&mut self, id: &ThreadId, session: SessionStatus) {
        if let Some(mut shell) = self.shell(id) {
            shell.session = Some(session);
            shell.updated_at = Utc::now();
            self.broadcast(Update::ThreadUpserted(shell));
        }
    }
}

fn transcript_mut<'a>(s: &'a mut Snapshot, id: &ThreadId) -> &'a mut Vec<Arc<TranscriptItem>> {
    let ix = match s.transcripts.iter().position(|(t, _)| t == id) {
        Some(ix) => ix,
        None => {
            s.transcripts.push((id.clone(), Vec::new()));
            s.transcripts.len() - 1
        }
    };
    &mut s.transcripts[ix].1
}

/// A made-up home folder to browse: the demo has no real machine behind it.
fn demo_listing(partial_path: &str) -> DirectoryListing {
    let (parent, prefix) = match partial_path.rfind('/') {
        Some(ix) => (&partial_path[..=ix], &partial_path[ix + 1..]),
        None => ("~/", partial_path),
    };
    DirectoryListing {
        parent_path: parent.to_owned(),
        entries: ["code", "Documents", "Downloads", "notes"]
            .into_iter()
            .filter(|name| name.to_lowercase().starts_with(&prefix.to_lowercase()))
            .map(|name| DirectoryEntry {
                name: name.to_owned(),
                full_path: format!("{parent}{name}"),
            })
            .collect(),
    }
}

impl DemoBackend {
    pub fn new(handle: Handle) -> Self {
        Self::with_snapshot(handle, demo_snapshot(Utc::now()))
    }

    pub fn with_snapshot(handle: Handle, snapshot: Snapshot) -> Self {
        Self {
            handle,
            inner: Arc::new(Mutex::new(DemoInner {
                snapshot,
                ..Default::default()
            })),
        }
    }

    /// Edits a project and tells the view, as the server's shell stream would.
    fn update_project(&self, id: &ProjectId, edit: impl FnOnce(&mut Project)) {
        let mut inner = self.inner.lock().unwrap();
        let found = inner
            .snapshot
            .projects
            .iter()
            .find(|p| &p.id == id)
            .cloned();
        if let Some(mut project) = found {
            edit(&mut project);
            inner.broadcast(Update::ProjectUpserted(project));
        }
    }

    fn start_turn(&self, thread_id: ThreadId, prompt: String, runtime_mode: RuntimeMode) {
        let inner = self.inner.clone();
        let tid = thread_id.clone();
        let task = self.handle.spawn(async move {
            let needs_approval = runtime_mode == RuntimeMode::ApprovalRequired;
            let mut prompt = prompt;
            loop {
                fake_turn(&inner, &tid, &prompt, needs_approval).await;
                // A turn waiting on an approval is not over; one that ended starts the next
                // queued message.
                let next = {
                    let mut g = inner.lock().unwrap();
                    if g.blocked.values().any(|(t, _)| t == &tid) {
                        None
                    } else {
                        g.start_queued(&tid, 0)
                    }
                };
                match next {
                    Some(text) => prompt = text,
                    None => break,
                }
            }
            let mut g = inner.lock().unwrap();
            g.turns.remove(&tid);
            g.publish_queue(&tid);
        });
        let mut inner = self.inner.lock().unwrap();
        if let Some(old) = inner.turns.insert(thread_id.clone(), task) {
            old.abort();
        }
        inner.publish_queue(&thread_id);
    }
}

impl Backend for DemoBackend {
    fn telegram_session(&self, _: &EnvironmentId) -> Option<kiln_client::session::RpcSession> {
        None
    }

    fn subscribe(&self) -> async_channel::Receiver<Update> {
        let (tx, rx) = async_channel::unbounded();
        let mut inner = self.inner.lock().unwrap();
        let _ = tx.try_send(Update::Snapshot(inner.snapshot.clone()));
        let _ = tx.try_send(Update::TasksLoaded {
            thread_id: ThreadId::new("t-sidebar"),
            tasks: demo_tasks(),
        });
        let _ = tx.try_send(Update::ContextLoaded {
            thread_id: ThreadId::new("t-sidebar"),
            context: Some(crate::model::usage::ContextWindow {
                used_tokens: 118_400,
                max_tokens: Some(200_000),
                auto_compact_threshold: Some(167_000),
                updated_at: Some(Utc::now()),
            }),
        });
        if inner.scheduled.is_empty() {
            let tasks = demo_scheduled_tasks(Utc::now());
            // The other machine has one too, with an id this one uses as well.
            let mut there = tasks[0].clone();
            there.title = "Update the devbox".into();
            there.prompt = "Install pending updates and say what changed.".into();
            there.project_id = ProjectId::new("p-api");
            inner
                .scheduled
                .insert(EnvironmentId::new("env-devbox"), vec![there]);
            inner
                .scheduled
                .insert(EnvironmentId::new("env-local"), tasks);
        }
        let _ = tx.try_send(Update::ProvidersUpdated {
            environment_id: EnvironmentId::new("env-devbox"),
            catalog: demo_catalog(),
        });
        for id in inner.scheduled.keys() {
            let _ = tx.try_send(inner.scheduled_update(id));
        }
        let _ = tx.try_send(Update::LinkedEnvironmentsSetting(inner.linked_environments));
        let _ = tx.try_send(Update::LimitRecoverySettings(inner.limit_recovery));
        let _ = tx.try_send(Update::WorktrunkSetting(inner.worktrunk));
        let _ = tx.try_send(Update::ProviderSettings {
            environment_id: EnvironmentId::new("env-local"),
            settings: demo_provider_settings(),
        });
        inner.subscribers.push(tx);
        rx
    }

    fn execute(&self, command: Command) {
        match command {
            Command::OpenEditor(_) => {}
            Command::SetLinkedEnvironments { enabled } => {
                let mut inner = self.inner.lock().unwrap();
                inner.linked_environments = enabled;
                inner.broadcast(Update::LinkedEnvironmentsSetting(enabled));
            }
            Command::ReadUsage {
                environment_ids,
                window,
                ..
            } => {
                let mut inner = self.inner.lock().unwrap();
                for environment_id in environment_ids {
                    let reading = kiln_client::usage::Reading {
                        summary: Some(std::sync::Arc::new(demo_usage::summary(
                            &environment_id,
                            &window,
                        ))),
                        ..Default::default()
                    };
                    inner.broadcast(Update::UsageRead {
                        environment_id,
                        window: window.clone(),
                        reading,
                    });
                }
            }
            Command::RefreshLimits {
                environment_ids,
                automatic,
            } => {
                let mut inner = self.inner.lock().unwrap();
                for environment_id in environment_ids {
                    inner.broadcast(Update::LimitsRead {
                        environment_id,
                        automatic,
                    });
                }
            }
            // The demo runs no CLIs, so no thread runs in one.
            Command::LoadSurface { .. } | Command::ResumeCli { .. } => {}
            Command::RefreshProviders => {
                let mut inner = self.inner.lock().unwrap();
                inner.broadcast(Update::ProvidersRefreshed(Ok(())));
            }
            // The demo has no server whose providers could change.
            Command::SetTextGenerationModel { .. }
            | Command::MutateProviderInstance { .. }
            | Command::UpdateProvider(_)
            | Command::UpdateAllProviders(_)
            | Command::RefreshUsageLimits { .. }
            | Command::RefreshWorkspaceSkills { .. }
            | Command::UpdateModelFavorites { .. } => {}
            Command::SetWorktrunk { enabled } => {
                let mut inner = self.inner.lock().unwrap();
                inner.worktrunk = enabled;
                inner.broadcast(Update::WorktrunkSetting(enabled));
            }
            Command::SetLimitRecoverySetting { setting, enabled } => {
                let mut inner = self.inner.lock().unwrap();
                match setting {
                    crate::model::LimitRecoverySetting::AutoResume => {
                        inner.limit_recovery.auto_resume = enabled
                    }
                    crate::model::LimitRecoverySetting::Snooze => {
                        inner.limit_recovery.snooze = enabled
                    }
                }
                let settings = inner.limit_recovery;
                inner.broadcast(Update::LimitRecoverySettings(settings));
            }
            Command::SaveScheduledTask {
                environment_id: on,
                request,
                input,
            } => {
                let mut inner = self.inner.lock().unwrap();
                let result = inner.save_scheduled(&on, &input);
                inner.finish_scheduled(&on, crate::model::TaskAction::Save(request), result);
            }
            Command::SetScheduledTaskEnabled {
                environment_id: on,
                id,
                enabled,
            } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(task) = inner.scheduled_task(&on, &id) {
                    task.enabled = enabled;
                    task.next_run_at = (enabled && !task.is_webhook())
                        .then(|| Utc::now() + chrono::Duration::minutes(15));
                }
                inner.finish_scheduled(&on, crate::model::TaskAction::Toggle, Ok(()));
            }
            Command::RunScheduledTask {
                environment_id: on,
                id,
            } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(task) = inner.scheduled_task(&on, &id) {
                    task.last_run = crate::model::LastRun::Succeeded;
                    task.last_run_at = Some(Utc::now());
                    task.run_count += 1;
                }
                inner.finish_scheduled(&on, crate::model::TaskAction::RunNow, Ok(()));
            }
            Command::DeleteScheduledTask {
                environment_id: on,
                id,
            } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(tasks) = inner.scheduled.get_mut(&on) {
                    tasks.retain(|t| t.id != id);
                }
                inner.finish_scheduled(&on, crate::model::TaskAction::Delete, Ok(()));
            }
            Command::SendMessage {
                thread_id,
                message_id,
                text,
                runtime_mode,
                model,
                attachments,
                context,
                mode,
            } => {
                let shown_attachments: Vec<MessageAttachment> = attachments
                    .iter()
                    .map(|a| MessageAttachment {
                        id: format!("demo-{}", a.name),
                        name: a.name.clone(),
                        mime_type: a.mime_type.clone(),
                        size_bytes: a.bytes.len() as u64,
                        kind: match a.mime_type.starts_with("image/") {
                            true => AttachmentKind::Image,
                            false => AttachmentKind::File,
                        },
                        local: Some(a.bytes.clone()),
                    })
                    .collect();
                if mode == SendMode::Queue {
                    let mut inner = self.inner.lock().unwrap();
                    let run_id = inner.id("run");
                    inner
                        .queues
                        .entry(thread_id.clone())
                        .or_default()
                        .push(QueuedMessage {
                            run_id,
                            message_id,
                            text,
                            attachments: shown_attachments,
                            context,
                        });
                    inner.publish_queue(&thread_id);
                    return;
                }
                {
                    let mut inner = self.inner.lock().unwrap();
                    inner.broadcast(Update::ItemUpserted {
                        thread_id: thread_id.clone(),
                        item: Arc::new(TranscriptItem {
                            turn: Default::default(),
                            id: message_id,
                            created_at: Utc::now(),
                            kind: ItemKind::UserMessage {
                                text: text.clone(),
                                attachments: shown_attachments,
                                context: crate::model::Excerpt::in_context(context.as_ref()),
                            },
                        }),
                    });
                    if let Some(mut shell) = inner.shell(&thread_id) {
                        if shell.title == "New thread" {
                            shell.title = title_from_prompt(&text);
                        }
                        shell.model = model;
                        shell.runtime_mode = runtime_mode;
                        shell.session = Some(SessionStatus::Running);
                        shell.last_error = None;
                        shell.updated_at = Utc::now();
                        inner.broadcast(Update::ThreadUpserted(shell));
                    }
                }
                self.start_turn(thread_id, text, runtime_mode);
            }
            Command::EditQueuedRun {
                thread_id,
                run_id,
                text,
                context,
            } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(queued) = inner
                    .queues
                    .get_mut(&thread_id)
                    .and_then(|q| q.iter_mut().find(|m| m.run_id == run_id))
                {
                    queued.text = text;
                    queued.context = context;
                }
                inner.publish_queue(&thread_id);
            }
            Command::CancelQueuedRun { thread_id, run_id } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(queue) = inner.queues.get_mut(&thread_id) {
                    queue.retain(|m| m.run_id != run_id);
                }
                inner.publish_queue(&thread_id);
            }
            // Steering restarts the demo's scripted turn with the message; starting one now is
            // the same while nothing runs.
            Command::SteerQueuedRun { thread_id, run_id }
            | Command::StartQueuedRun { thread_id, run_id } => {
                let started = {
                    let mut inner = self.inner.lock().unwrap();
                    let index = inner
                        .queues
                        .get(&thread_id)
                        .and_then(|q| q.iter().position(|m| m.run_id == run_id));
                    index.and_then(|ix| inner.start_queued(&thread_id, ix))
                };
                if let Some(text) = started {
                    self.start_turn(thread_id, text, RuntimeMode::FullAccess);
                }
            }
            Command::SearchThreads {
                query,
                environment_ids,
            } => {
                let mut inner = self.inner.lock().unwrap();
                let matcher = kiln_search::MessageMatcher::new(&query);
                let mut hits: Vec<crate::model::search::SearchHit> = Vec::new();
                for (thread_id, items) in &inner.snapshot.transcripts {
                    let Some(project) = inner
                        .snapshot
                        .threads
                        .iter()
                        .find(|t| &t.id == thread_id)
                        .and_then(|t| {
                            inner
                                .snapshot
                                .projects
                                .iter()
                                .find(|p| p.id == t.project_id)
                        })
                    else {
                        continue;
                    };
                    // The newest matching message of each thread, as the server picks one.
                    let best = items.iter().rev().find_map(|item| {
                        let (text, from_user) = match &item.kind {
                            ItemKind::UserMessage { text, .. } => (text, true),
                            ItemKind::AssistantMessage { markdown, .. } => (markdown, false),
                            _ => return None,
                        };
                        matcher.grade(text).map(|m| (item, text, from_user, m))
                    });
                    if let Some((item, text, from_user, matched)) = best {
                        hits.push(crate::model::search::SearchHit {
                            environment_id: project.environment_id.clone(),
                            thread_id: thread_id.clone(),
                            message_id: Some(item.id.as_str().to_owned()),
                            from_user,
                            snippet: kiln_search::build_search_snippet(text, matched.offset),
                            created_at: Some(item.created_at.to_rfc3339()),
                            quality: Some(matched.quality),
                            hits: Some(1),
                        });
                    }
                }
                for environment_id in environment_ids {
                    let result = Ok(hits
                        .iter()
                        .filter(|h| h.environment_id == environment_id)
                        .cloned()
                        .collect());
                    inner.broadcast(Update::ThreadsSearched {
                        query: query.clone(),
                        environment_id,
                        result,
                    });
                }
            }
            Command::SearchEntries { target, query, .. } => {
                let result = Ok(files::search(&query, PATH_SEARCH_LIMIT, None));
                self.inner
                    .lock()
                    .unwrap()
                    .broadcast(Update::EntriesSearched {
                        target,
                        query,
                        result,
                    });
            }
            Command::SearchPaletteFiles {
                request_id, query, ..
            } => {
                let result = Ok(files::search(
                    &query,
                    PATH_SEARCH_LIMIT,
                    Some(EntryKind::File),
                ));
                self.inner
                    .lock()
                    .unwrap()
                    .broadcast(Update::PaletteFilesSearched { request_id, result });
            }
            Command::Stop { thread_id } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(task) = inner.turns.remove(&thread_id) {
                    task.abort();
                }
                let id = inner.id("err");
                inner.broadcast(Update::ItemUpserted {
                    thread_id: thread_id.clone(),
                    item: Arc::new(TranscriptItem {
                        turn: Default::default(),
                        id: ItemId::new(id),
                        created_at: Utc::now(),
                        kind: ItemKind::Error {
                            message: "Turn interrupted by user.".into(),
                            usage_limit: None,
                        },
                    }),
                });
                inner.set_session(&thread_id, SessionStatus::Interrupted);
            }
            Command::RespondToApproval {
                thread_id,
                request_id,
                decision,
            } => {
                let blocked = {
                    let mut inner = self.inner.lock().unwrap();
                    resolve_approval(&mut inner, &thread_id, &request_id, decision);
                    inner.blocked.remove(&request_id)
                };
                if let Some((thread_id, prompt)) = blocked {
                    let inner = self.inner.clone();
                    let tid = thread_id.clone();
                    let task = self.handle.spawn(async move {
                        if decision.is_approved() {
                            finish_turn(&inner, &tid, &prompt).await;
                        } else {
                            let mut g = inner.lock().unwrap();
                            let id = g.id("msg");
                            g.broadcast(Update::ItemUpserted {
                                thread_id: tid.clone(),
                                item: Arc::new(TranscriptItem {
                                    turn: Default::default(),
                                    id: ItemId::new(id),
                                    created_at: Utc::now(),
                                    kind: ItemKind::AssistantMessage {
                                        markdown:
                                            "Okay — I won't run that. What should I do instead?"
                                                .into(),
                                        streaming: false,
                                    },
                                }),
                            });
                            g.set_session(&tid, SessionStatus::Ready);
                        }
                    });
                    self.inner.lock().unwrap().turns.insert(thread_id, task);
                }
            }
            Command::LaunchThread {
                thread_id,
                message_id,
                environment_id,
                target,
                text,
                model,
                runtime_mode,
                workspace,
                attachments,
                surface: _,
            } => {
                let project_id = match target {
                    LaunchTarget::Project(project) => project,
                    // The demo world keeps nothing for "No project": use any project there.
                    LaunchTarget::NoProject => {
                        let inner = self.inner.lock().unwrap();
                        match inner
                            .snapshot
                            .projects
                            .iter()
                            .find(|p| p.environment_id == environment_id)
                        {
                            Some(project) => project.id.clone(),
                            None => return,
                        }
                    }
                };
                let (branch, worktree_path) = match workspace {
                    WorkspacePlan::Root { branch } => (branch, None),
                    WorkspacePlan::ExistingWorktree {
                        worktree_path,
                        branch,
                    } => (branch, Some(worktree_path)),
                    WorkspacePlan::Worktree { branch, .. } => {
                        let branch = branch.unwrap_or_else(|| {
                            format!("kiln/{:08x}", uuid::Uuid::new_v4().as_u128() as u32)
                        });
                        let path = format!("~/.t3/worktrees/demo/{}", branch.replace('/', "-"));
                        (Some(branch), Some(path))
                    }
                };
                let now = Utc::now();
                self.inner
                    .lock()
                    .unwrap()
                    .broadcast(Update::ThreadUpserted(ThreadShell {
                        id: thread_id.clone(),
                        project_id,
                        title: "New thread".into(),
                        session: None,
                        has_pending_approval: false,
                        last_error: None,
                        created_at: now,
                        updated_at: now,
                        branch,
                        worktree_path,
                        model: model.clone(),
                        runtime_mode,
                        archived: false,
                        activity: Default::default(),
                        pull_requests: Default::default(),
                        issues: Default::default(),
                        lineage: Default::default(),
                    }));
                self.execute(Command::SendMessage {
                    thread_id,
                    message_id,
                    text,
                    model,
                    runtime_mode,
                    attachments,
                    context: None,
                    mode: SendMode::Start,
                });
            }
            // Demo attachments carry their bytes.
            Command::LoadAttachment { .. } => {}
            // The demo machine is this one: an image a message names is read from disk.
            Command::LoadMarkdownImage { thread_id, source } => {
                let path = crate::model::markdown_images::media_path(&source);
                let result = std::fs::read(&path)
                    .map(std::sync::Arc::<[u8]>::from)
                    .map_err(|error| error.to_string());
                self.inner
                    .lock()
                    .unwrap()
                    .broadcast(Update::AttachmentLoaded {
                        attachment_id: crate::model::markdown_image_key(&thread_id, &source),
                        result,
                    });
            }
            // The demo's page is drawn with this machine's headless Chrome, as the app draws one.
            Command::LoadHtmlRender {
                attachment_id,
                appearance,
                ..
            } => {
                let inner = self.inner.clone();
                self.handle.spawn(async move {
                    let html = kiln_html::theme::inject_bootstrap(DEMO_CHART_HTML);
                    let result = crate::client::draw_html_render(html, appearance)
                        .await
                        .map(std::sync::Arc::<[u8]>::from);
                    inner.lock().unwrap().broadcast(Update::AttachmentLoaded {
                        attachment_id: crate::model::html_render_key(&attachment_id, appearance),
                        result,
                    });
                });
            }
            Command::OpenHtmlRender { .. } => {}
            Command::LoadIssue { link, .. } => {
                let status = demo_issue_status(&link);
                self.inner.lock().unwrap().broadcast(Update::IssueLoaded {
                    id: link.id,
                    result: Ok(status),
                });
            }
            Command::ReadPullRequest { target, reads, .. } => {
                let mut inner = self.inner.lock().unwrap();
                for (method, request) in reads {
                    inner.broadcast(Update::PullRequestRead {
                        answer: demo_pull_request_answer(&target, method),
                        target: target.clone(),
                        request,
                    });
                }
            }
            Command::UnlinkIssue { thread_id, link } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(mut shell) = inner.shell(&thread_id) {
                    shell.issues.links.retain(|existing| existing.id != link.id);
                    inner.broadcast(Update::ThreadUpserted(shell));
                }
            }
            Command::ReadDraftWorktrees {
                request_id,
                cwd,
                branch,
                ..
            } => {
                let current = branch.is_some();
                let reference = GitRef {
                    name: branch.unwrap_or_else(|| "feature/demo".into()),
                    current,
                    is_remote: false,
                    is_default: false,
                    worktree_path: Some(if current { cwd } else { format!("{cwd}-demo") }),
                };
                self.inner
                    .lock()
                    .unwrap()
                    .broadcast(Update::DraftWorktreesRead {
                        request_id,
                        result: Ok(RefList {
                            is_repo: true,
                            refs: vec![reference],
                            total_count: 1,
                            ..RefList::default()
                        }),
                    });
            }
            Command::LoadRefs {
                environment_id,
                cwd,
                query,
                cursor,
            } => {
                // A repository with enough branches to need a second page.
                let all: Vec<GitRef> = [
                    ("main".to_owned(), false, true, true),
                    ("feature/demo".to_owned(), false, false, false),
                    ("origin/main".to_owned(), true, false, false),
                ]
                .into_iter()
                .chain((1..=247).map(|n| (format!("demo/branch-{n:03}"), false, false, false)))
                .map(|(name, is_remote, current, is_default)| GitRef {
                    name,
                    is_remote,
                    current,
                    is_default,
                    worktree_path: None,
                })
                .filter(|r| r.name.contains(&query))
                .collect();
                let start = (cursor as usize).min(all.len());
                let end = (start + crate::model::draft::REFS_PAGE_SIZE as usize).min(all.len());
                let list = RefList {
                    is_repo: true,
                    has_primary_remote: true,
                    refs: all[start..end].to_vec(),
                    next_cursor: (end < all.len()).then_some(end as u64),
                    total_count: all.len() as u64,
                };
                self.inner.lock().unwrap().broadcast(Update::RefsLoaded {
                    environment_id,
                    cwd,
                    query,
                    cursor,
                    result: Ok(list),
                });
            }
            Command::CreateProject {
                environment_id,
                project_id,
                title,
                workspace_root,
            } => {
                self.inner
                    .lock()
                    .unwrap()
                    .broadcast(Update::ProjectUpserted(Project {
                        id: project_id,
                        environment_id,
                        name: title,
                        workspace_root,
                        archived: false,
                        repository_key: None,
                        repository_name: None,
                        repository_at_root: false,
                        default_workspace: None,
                        pinned: false,
                        settings: Default::default(),
                    }));
            }
            Command::BrowseDirectory {
                environment_id,
                partial_path,
            } => {
                let result = Ok(demo_listing(&partial_path));
                self.inner
                    .lock()
                    .unwrap()
                    .broadcast(Update::DirectoryBrowsed {
                        environment_id,
                        partial_path,
                        result,
                    });
            }
            Command::ListDirectory {
                environment_id,
                cwd,
                directory,
            } => {
                let result = files::list(&directory);
                self.inner
                    .lock()
                    .unwrap()
                    .broadcast(Update::DirectoryListed {
                        environment_id,
                        cwd,
                        directory,
                        result,
                    });
            }
            Command::ReadImage {
                environment_id,
                cwd,
                path,
                ..
            } => {
                let result = files::read_image(&path);
                self.inner.lock().unwrap().broadcast(Update::FileRead {
                    environment_id,
                    cwd,
                    path,
                    result,
                });
            }
            Command::ReadFile {
                environment_id,
                cwd,
                path,
            } => {
                let result = files::read(&path);
                self.inner.lock().unwrap().broadcast(Update::FileRead {
                    environment_id,
                    cwd,
                    path,
                    result,
                });
            }
            // The demo world has no servers to pair with.
            Command::AddEnvironment { .. }
            | Command::RemoveEnvironment { .. }
            | Command::ReconnectEnvironment { .. }
            | Command::RefreshNetworkAccess
            | Command::SetRemoteAccess { .. }
            | Command::AskServerWork
            | Command::StopServer { .. }
            | Command::SetBuiltInTailscale { .. }
            | Command::ControlServer { .. }
            | Command::RestartServerWhenIdle(_)
            | Command::SetTailscaleHostname { .. }
            | Command::CreatePairingLink { .. }
            | Command::RevokeDevice { .. }
            | Command::RevokePairingLink { .. }
            | Command::RevokeOtherDevices
            | Command::RefreshLinks
            | Command::LinkEnvironment { .. }
            | Command::Import(_)
            | Command::UnlinkEnvironment { .. }
            | Command::DiscoverMachines
            | Command::RequestAccess { .. }
            | Command::RefreshMachines
            | Command::LinkMachine { .. }
            | Command::UnlinkMachine { .. }
            | Command::AnswerAccessRequest { .. }
            | Command::SetAccessRequestsEnabled(_) => {}
            Command::RenameEnvironment {
                environment_id,
                label,
            } => {
                let mut inner = self.inner.lock().unwrap();
                let known = inner
                    .snapshot
                    .environments
                    .iter()
                    .find(|e| e.id == environment_id)
                    .cloned();
                if let Some(environment) = known {
                    inner.broadcast(Update::EnvironmentUpserted(Environment {
                        label,
                        ..environment
                    }));
                }
            }
            Command::ArchiveThread { thread_id } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(mut shell) = inner.shell(&thread_id) {
                    shell.archived = true;
                    inner.broadcast(Update::ThreadUpserted(shell));
                }
            }
            Command::UnarchiveThread { thread_id } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(mut shell) = inner.shell(&thread_id) {
                    shell.archived = false;
                    inner.broadcast(Update::ThreadUpserted(shell));
                }
            }
            Command::VisitThread {
                thread_id,
                visited_at,
                ..
            } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(mut shell) = inner.shell(&thread_id)
                    && shell
                        .activity
                        .last_visited_at
                        .is_none_or(|v| v < visited_at)
                {
                    shell.activity.last_visited_at = Some(visited_at);
                    inner.broadcast(Update::ThreadUpserted(shell));
                }
            }
            Command::SetThreadSettled { thread_id, settled } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(mut shell) = inner.shell(&thread_id) {
                    shell.activity.settled = settled;
                    shell.activity.settled_at = settled.then(Utc::now);
                    shell.activity.unsettled_at = (!settled).then(Utc::now);
                    inner.broadcast(Update::ThreadUpserted(shell));
                }
            }
            Command::SetThreadPinned { thread_id, pinned } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(mut shell) = inner.shell(&thread_id) {
                    let a = &mut shell.activity;
                    a.pinned_at = pinned.then(Utc::now);
                    if pinned {
                        // Pinning brings a settled or snoozed thread back, as the server does.
                        a.settled = false;
                        a.settled_at = None;
                        a.snoozed_until = None;
                        a.snoozed_at = None;
                    }
                    inner.broadcast(Update::ThreadUpserted(shell));
                }
            }
            Command::SnoozeThread { thread_id, until } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(mut shell) = inner.shell(&thread_id) {
                    shell.activity.snoozed_until = Some(until);
                    shell.activity.snoozed_at = Some(Utc::now());
                    inner.broadcast(Update::ThreadUpserted(shell));
                }
            }
            Command::WakeThread { thread_id } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(mut shell) = inner.shell(&thread_id) {
                    shell.activity.snoozed_until = None;
                    shell.activity.snoozed_at = None;
                    inner.broadcast(Update::ThreadUpserted(shell));
                }
            }
            Command::MarkThreadUnread { thread_id } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(mut shell) = inner.shell(&thread_id)
                    && let Some(completed) = shell.activity.run_completed_at
                {
                    shell.activity.last_visited_at =
                        Some(completed - chrono::Duration::milliseconds(1));
                    inner.broadcast(Update::ThreadUpserted(shell));
                }
            }
            Command::SetThreadAutoSettle { thread_id, enabled } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(mut shell) = inner.shell(&thread_id) {
                    shell.activity.auto_settle_disabled = !enabled;
                    inner.broadcast(Update::ThreadUpserted(shell));
                }
            }
            Command::UnlinkPullRequest { thread_id, .. } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(mut shell) = inner.shell(&thread_id) {
                    shell.pull_requests = ThreadPullRequests::default();
                    inner.broadcast(Update::ThreadUpserted(shell));
                }
            }
            Command::SetPullRequestWatching {
                thread_id,
                url,
                watching,
            } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(mut shell) = inner.shell(&thread_id) {
                    for link in &mut shell.pull_requests.links {
                        if link.url == url {
                            link.watching = watching;
                        }
                    }
                    inner.broadcast(Update::ThreadUpserted(shell));
                }
            }
            // The demo has no model to write titles.
            Command::RegenerateThreadTitle { .. } => {}
            Command::RenameThread { thread_id, title } => {
                let mut inner = self.inner.lock().unwrap();
                if let Some(mut shell) = inner.shell(&thread_id) {
                    shell.title = title;
                    inner.broadcast(Update::ThreadUpserted(shell));
                }
            }
            // A thread on another machine, read through this one: the demo pretends the machine
            // named "env-offline" does not answer, and any other has a working agent.
            Command::OpenLinkedThread {
                id, environment_id, ..
            } => {
                let mut inner = self.inner.lock().unwrap();
                if environment_id == "env-offline" {
                    inner.broadcast(Update::LinkedRead {
                        thread_id: id,
                        read: LinkedRead {
                            error: Some(kiln_client::linked::ReadError {
                                reason: kiln_client::linked::ReadFailure::Unreachable,
                                label: Some("Build box".into()),
                                message: "Build box did not answer.".into(),
                            }),
                            ..LinkedRead::default()
                        },
                    });
                } else {
                    inner.broadcast(Update::TranscriptLoaded {
                        thread_id: id.clone(),
                        items: demo_linked_transcript(false)
                            .into_iter()
                            .map(Arc::new)
                            .collect(),
                    });
                    inner.broadcast(Update::LinkedRead {
                        thread_id: id,
                        read: LinkedRead {
                            live: true,
                            working: true,
                            title: Some("Run the benchmarks on the devbox".into()),
                            more_history: true,
                            loaded: true,
                            ..LinkedRead::default()
                        },
                    });
                }
            }
            Command::LoadEarlierLinked { id } => {
                let mut inner = self.inner.lock().unwrap();
                inner.broadcast(Update::TranscriptLoaded {
                    thread_id: id.clone(),
                    items: demo_linked_transcript(true)
                        .into_iter()
                        .map(Arc::new)
                        .collect(),
                });
                inner.broadcast(Update::LinkedRead {
                    thread_id: id,
                    read: LinkedRead {
                        live: true,
                        working: true,
                        title: Some("Run the benchmarks on the devbox".into()),
                        loaded: true,
                        ..LinkedRead::default()
                    },
                });
            }
            Command::RetryLinkedThread { .. } => {}
            Command::DeleteThread { thread_id } => {
                self.inner
                    .lock()
                    .unwrap()
                    .broadcast(Update::ThreadRemoved(thread_id));
            }
            Command::RenameProject { project_id, title } => {
                self.update_project(&project_id, |project| project.name = title);
            }
            Command::SetProjectArchived {
                project_id,
                archived,
            } => self.update_project(&project_id, |project| project.archived = archived),
            Command::SetProjectPinned { project_id, pinned } => {
                self.update_project(&project_id, |project| project.pinned = pinned)
            }
            Command::UpdateProject { project_id, change } => {
                self.update_project(&project_id, |project| match change {
                    ProjectChange::DefaultModel(model) => project.settings.default_model = model,
                    ProjectChange::DefaultThreadEnvMode(mode) => project.default_workspace = mode,
                    ProjectChange::AutoPull(on) => project.settings.auto_pull = on,
                    ProjectChange::Scripts(scripts) => project.settings.scripts = scripts,
                })
            }
            Command::LoadArchived { environment_id } => {
                let mut inner = self.inner.lock().unwrap();
                let projects: Vec<Project> = inner
                    .snapshot
                    .projects
                    .iter()
                    .filter(|p| p.environment_id == environment_id)
                    .cloned()
                    .collect();
                let threads: Vec<ThreadShell> = inner
                    .snapshot
                    .threads
                    .iter()
                    .filter(|t| t.archived && projects.iter().any(|p| p.id == t.project_id))
                    .cloned()
                    .collect();
                inner.broadcast(Update::ArchivedLoaded {
                    environment_id,
                    result: Ok(ArchivedSnapshot { projects, threads }),
                });
            }
            Command::DeleteProject { project_id } => {
                self.inner
                    .lock()
                    .unwrap()
                    .broadcast(Update::ProjectRemoved(project_id));
            }
            Command::LoadGitStatus { thread_id, .. } => {
                let mut inner = self.inner.lock().unwrap();
                let stage = inner.git_stage.get(&thread_id).copied().unwrap_or(0);
                inner.broadcast(Update::GitStatusLoaded {
                    thread_id,
                    result: Ok(demo_git_status(stage)),
                });
            }
            Command::RunGitAction {
                thread_id,
                action_id,
                action,
                feature_branch,
                ..
            } => {
                let inner = self.inner.clone();
                self.handle.spawn(async move {
                    let say = |label: &str| {
                        inner.lock().unwrap().broadcast(Update::GitActionProgress {
                            thread_id: thread_id.clone(),
                            action_id: action_id.clone(),
                            label: Some(label.to_owned()),
                            output: None,
                        });
                    };
                    let mut stage = inner
                        .lock()
                        .unwrap()
                        .git_stage
                        .get(&thread_id)
                        .copied()
                        .unwrap_or(0);
                    if action.commits() {
                        if feature_branch {
                            say("Preparing feature branch...");
                            git_pause(300).await;
                        }
                        say("Committing...");
                        git_pause(400).await;
                        stage = stage.max(1);
                    }
                    if matches!(
                        action,
                        GitAction::Push
                            | GitAction::CommitPush
                            | GitAction::CommitPushPr
                            | GitAction::CreatePr
                    ) {
                        say("Pushing...");
                        git_pause(400).await;
                        stage = stage.max(2);
                    }
                    let mut notice = GitNotice {
                        title: "Committed 1a2b3c4".into(),
                        description: Some("Add git actions to the thread header".into()),
                        cta: Cta::Run {
                            label: "Push".into(),
                            action: GitAction::Push,
                        },
                        failed: false,
                    };
                    if stage == 2 {
                        notice.title = "Pushed 1a2b3c4 to origin/feature/git-actions".into();
                        notice.cta = Cta::Run {
                            label: "Create PR".into(),
                            action: GitAction::CreatePr,
                        };
                    }
                    if matches!(action, GitAction::CreatePr | GitAction::CommitPushPr) {
                        say("Creating PR...");
                        git_pause(400).await;
                        stage = 3;
                        notice.title = "Created PR #42".into();
                        notice.description = Some("Git actions in the thread header".into());
                        notice.cta = Cta::OpenPullRequest {
                            label: "View PR".into(),
                            url: "https://github.com/acme/app/pull/42".into(),
                        };
                    }
                    let mut inner = inner.lock().unwrap();
                    inner.git_stage.insert(thread_id.clone(), stage);
                    inner.broadcast(Update::GitActionFinished {
                        thread_id,
                        action_id,
                        result: Ok(GitActionResult {
                            notice,
                            created_branch: None,
                        }),
                    });
                });
            }
            Command::PullGitBranch {
                thread_id,
                action_id,
                ..
            } => {
                self.inner
                    .lock()
                    .unwrap()
                    .broadcast(Update::GitActionFinished {
                        thread_id,
                        action_id,
                        result: Ok(GitActionResult {
                            notice: GitNotice {
                                title: "Already up to date".into(),
                                description: None,
                                cta: Cta::None,
                                failed: false,
                            },
                            created_branch: None,
                        }),
                    });
            }
            Command::SetThreadBranch { .. } => {}
            // Answers are applied optimistically by the view-model; the scripted agent moves on
            // without them.
            Command::RespondToQuestion { .. }
            | Command::DismissQuestion { .. }
            | Command::AnswerSecret { .. }
            | Command::AnswerLinkRequest { .. } => {}
            // The scripted threads have no agent session: the sign-in card plays along.
            Command::StartMcpSignIn { thread_id, server } => {
                self.inner
                    .lock()
                    .unwrap()
                    .broadcast(Update::McpSignInStarted {
                        thread_id,
                        server,
                        result: Ok(Some("https://example.com/oauth/authorize".into())),
                    });
            }
            Command::CompleteMcpSignIn {
                thread_id, server, ..
            } => {
                self.inner
                    .lock()
                    .unwrap()
                    .broadcast(Update::McpSignInCompleted {
                        thread_id,
                        server,
                        result: Ok(()),
                    });
            }
            // The scripted threads have no checkpoints to rewind.
            Command::RevertToTurn { .. } => {}
            Command::LoadDiff {
                thread_id, scope, ..
            } => {
                let inner = self.inner.clone();
                self.handle.spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    inner.lock().unwrap().broadcast(Update::DiffLoaded {
                        thread_id,
                        scope,
                        result: Ok(DEMO_DIFF.to_owned()),
                    });
                });
            }
        }
    }
}

fn resolve_approval(
    inner: &mut DemoInner,
    thread_id: &ThreadId,
    request: &RequestId,
    decision: ApprovalDecision,
) {
    let found = inner
        .snapshot
        .transcripts
        .iter()
        .find(|(t, _)| t == thread_id)
        .and_then(|(_, items)| {
            items.iter().find(|i| {
                matches!(&i.kind, ItemKind::Approval { request_id, .. } if request_id == request)
            })
        })
        .cloned();
    if let Some(mut item) = found {
        if let ItemKind::Approval { state, .. } = &mut Arc::make_mut(&mut item).kind {
            *state = ApprovalState::Resolved(decision);
        }
        inner.broadcast(Update::ItemUpserted {
            thread_id: thread_id.clone(),
            item,
        });
    }
}

fn title_from_prompt(text: &str) -> String {
    let line = text.lines().next().unwrap_or_default();
    let mut title: String = line.chars().take(48).collect();
    if line.chars().count() > 48 {
        title.push('…');
    }
    title
}

/// A pretend git step's time: `KILN_DEMO_GIT_MS` stretches it, to catch a screenshot mid-action.
async fn git_pause(ms: u64) {
    let ms = std::env::var("KILN_DEMO_GIT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(ms);
    sleep_ms(ms).await;
}

async fn sleep_ms(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

async fn fake_turn(
    inner: &Arc<Mutex<DemoInner>>,
    thread_id: &ThreadId,
    prompt: &str,
    needs_approval: bool,
) {
    sleep_ms(400).await;
    let tool_id = {
        let mut g = inner.lock().unwrap();
        let id = g.id("tool");
        g.broadcast(Update::ItemUpserted {
            thread_id: thread_id.clone(),
            item: Arc::new(tool_item(&id, ToolStatus::Running, "")),
        });
        id
    };
    sleep_ms(700).await;
    {
        let mut g = inner.lock().unwrap();
        g.broadcast(Update::ItemUpserted {
            thread_id: thread_id.clone(),
            item: Arc::new(tool_item(
                &tool_id,
                ToolStatus::Completed,
                "Cargo.toml\ncrates/\ndocs/\nspikes/\n",
            )),
        });
    }
    if needs_approval {
        let mut g = inner.lock().unwrap();
        let request = RequestId::new(g.id("req"));
        let id = g.id("approval");
        g.blocked
            .insert(request.clone(), (thread_id.clone(), prompt.to_string()));
        g.broadcast(Update::ItemUpserted {
            thread_id: thread_id.clone(),
            item: Arc::new(TranscriptItem {
                turn: Default::default(),
                id: ItemId::new(id),
                created_at: Utc::now(),
                kind: ItemKind::Approval {
                    request_id: request,
                    summary: "Run command: cargo test --workspace".into(),
                    detail: "$ cargo test --workspace".into(),
                    app_name: None,
                    options: Vec::new(),
                    state: ApprovalState::Pending,
                    unanswerable: None,
                    by_subagent: false,
                },
            }),
        });
        if let Some(mut shell) = g.shell(thread_id) {
            shell.has_pending_approval = true;
            g.broadcast(Update::ThreadUpserted(shell));
        }
        return;
    }
    finish_turn(inner, thread_id, prompt).await;
}

async fn finish_turn(inner: &Arc<Mutex<DemoInner>>, thread_id: &ThreadId, prompt: &str) {
    let reply = format!(
        "Here's what I found for **{}**:\n\n\
         - The workspace has `{}` crates wired up.\n\
         - Nothing needs changing yet.\n\n\
         ```rust\nfn main() {{\n    println!(\"hello from kiln\");\n}}\n```\n\n\
         Let me know if you want me to keep going.",
        title_from_prompt(prompt),
        10
    );
    let msg_id = {
        let mut g = inner.lock().unwrap();
        if let Some(mut shell) = g.shell(thread_id) {
            shell.has_pending_approval = false;
            g.broadcast(Update::ThreadUpserted(shell));
        }
        let id = ItemId::new(g.id("msg"));
        g.broadcast(Update::ItemUpserted {
            thread_id: thread_id.clone(),
            item: Arc::new(TranscriptItem {
                turn: Default::default(),
                id: id.clone(),
                created_at: Utc::now(),
                kind: ItemKind::AssistantMessage {
                    markdown: String::new(),
                    streaming: true,
                },
            }),
        });
        id
    };
    let mut chunk = String::new();
    for word in reply.split_inclusive(' ') {
        chunk.push_str(word);
        if chunk.len() > 12 {
            sleep_ms(35).await;
            inner.lock().unwrap().broadcast(Update::AssistantDelta {
                thread_id: thread_id.clone(),
                item_id: msg_id.clone(),
                delta: std::mem::take(&mut chunk),
            });
        }
    }
    let mut g = inner.lock().unwrap();
    if !chunk.is_empty() {
        g.broadcast(Update::AssistantDelta {
            thread_id: thread_id.clone(),
            item_id: msg_id.clone(),
            delta: chunk,
        });
    }
    let full = g
        .snapshot
        .transcripts
        .iter()
        .find(|(t, _)| t == thread_id)
        .and_then(|(_, items)| items.iter().find(|i| i.id == msg_id))
        .cloned();
    if let Some(mut item) = full {
        if let ItemKind::AssistantMessage { streaming, .. } = &mut Arc::make_mut(&mut item).kind {
            *streaming = false;
        }
        g.broadcast(Update::ItemUpserted {
            thread_id: thread_id.clone(),
            item,
        });
    }
    g.turns.remove(thread_id);
    g.set_session(thread_id, SessionStatus::Ready);
}

fn tool_item(id: &str, status: ToolStatus, detail: &str) -> TranscriptItem {
    TranscriptItem {
        turn: Default::default(),
        id: ItemId::new(id),
        created_at: Utc::now(),
        kind: ItemKind::ToolCall {
            call: Default::default(),
            name: "Bash".into(),
            summary: "ls".into(),
            status,
            detail: detail.into(),
        },
    }
}

// ---- seeded demo data ---------------------------------------------------------

/// Linked pull requests for the demo threads: `(number, state)`, the last one current.
fn demo_pull_requests(prs: &[(u64, PullRequestState)]) -> ThreadPullRequests {
    let links: Vec<PullRequestRef> = prs
        .iter()
        .map(|(number, state)| PullRequestRef {
            number: *number,
            host: "github.com".into(),
            repository: "pingdotgg/t3code".into(),
            url: format!("https://github.com/pingdotgg/t3code/pull/{number}"),
            title: Some(format!("Pull request {number}")),
            state: Some(*state),
            watching: false,
            snapshot: None,
        })
        .collect();
    ThreadPullRequests {
        current: links.len().checked_sub(1),
        badge: prs.last().map(|(_, state)| PullRequestBadge {
            state: *state,
            kind: BadgeKind::PullRequest {
                others: prs.len() - 1,
            },
        }),
        links,
        branch: None,
    }
}

/// Two review threads, one of them outdated, and a review that asks for changes.
fn demo_activity(repository: &str, number: u64) -> wire::PullRequestActivity {
    let url = format!("https://github.com/{repository}/pull/{number}");
    let said = |id: &str, login: &str, body: &str, at: &str| {
        serde_json::json!({
            "id": id, "body": body, "createdAt": at, "url": format!("{url}#{id}"),
            "author": {"login": login, "name": null, "avatarUrl": null},
        })
    };
    let mut review = said(
        "review-1",
        "maria",
        "Please add a test for a turn that ends while the sidebar is closed.",
        "2026-12-01T12:00:00Z",
    );
    review["kind"] = "review".into();
    review["path"] = serde_json::Value::Null;
    review["reviewState"] = "CHANGES_REQUESTED".into();
    serde_json::from_value(serde_json::json!({
        "comments": [review], "commentCount": 4, "commentsTruncated": false, "commits": [],
        "reviewThreads": [
            {
                "id": "thread-1", "path": "src/sidebar.rs", "line": 128, "side": "right",
                "isResolved": false, "isOutdated": false,
                "comments": [
                    said("r1", "octo", "This reads the clock on every row. Can it be passed in?",
                         "2026-12-01T10:00:00Z"),
                    said("r2", "maria", "Agreed, one read per frame is enough.",
                         "2026-12-01T10:05:00Z"),
                ],
            },
            {
                "id": "thread-2", "path": "src/state.rs", "line": null, "side": "right",
                "isResolved": false, "isOutdated": true,
                "comments": [said("r3", "octo", "Is this still needed?", "2026-12-01T11:00:00Z")],
            },
        ],
    }))
    .expect("the demo's activity follows the contract")
}

/// What reading a demo pull request says: two failing checks, one running and one waiting.
fn demo_pull_request_answer(
    target: &PullRequestTarget,
    method: PullRequestMethod,
) -> PullRequestAnswer {
    let wire::PullRequestRef {
        repository, number, ..
    } = &target.reference;
    let check = |name: &str, status, description: Option<&str>| wire::PullRequestCheck {
        name: name.into(),
        status,
        description: description.map(str::to_owned),
        url: Some(format!("https://github.com/{repository}/actions")),
        required: None,
        placeholder: None,
    };
    use wire::PullRequestCheckStatus as S;
    let checks = vec![
        check("Test (Linux)", S::Failure, Some("Failed after 4m 12s")),
        check("Lint", S::Cancelled, None),
        check("Test (macOS)", S::Pending, None),
        check("Deploy preview", S::ActionRequired, None),
        check("Format", S::Success, None),
    ];
    let state = kiln_protocol::orchestration::PullRequestState::Open;
    let observed_at = Some(Utc::now().timestamp_millis());
    match method {
        PullRequestMethod::Checks => PullRequestAnswer::Checks(Ok(Some(wire::PullRequestChecks {
            observed_at,
            state,
            checks,
            workflow_approvals_required: None,
        }))),
        PullRequestMethod::Activity => {
            PullRequestAnswer::Activity(Ok(Box::new(demo_activity(repository, *number))))
        }
        PullRequestMethod::Detail => {
            let now = Utc::now().to_rfc3339();
            PullRequestAnswer::Detail(Ok(Box::new(wire::PullRequestDetail {
                provider: "github".into(),
                capabilities: Default::default(),
                viewer_permissions: wire::PullRequestViewerPermissions::none(),
                merge_capabilities: Default::default(),
                project_id: target.reference.project_id.clone(),
                project_title: repository.clone(),
                workspace_root: "~/projects".into(),
                repository: repository.clone(),
                number: *number,
                observed_at,
                workflow_approvals_required: None,
                facts: wire::PullRequestFacts {
                    title: format!(
                        "Pull request {number}: keep the sidebar in step with the server while a turn is running"
                    ),
                    body: String::new(),
                    url: format!("https://github.com/{repository}/pull/{number}"),
                    author: None,
                    state,
                    is_draft: false,
                    mergeability: kiln_protocol::orchestration::Mergeability::Unknown,
                    additions: 12,
                    deletions: 3,
                    changed_files: 2,
                    head_branch: "feature".into(),
                    head_repository_name_with_owner: None,
                    head_sha: None,
                    base_branch: "main".into(),
                    created_at: now.clone(),
                    updated_at: now,
                    merged_at: None,
                    merge_commit_sha: None,
                    merged_by: None,
                    closed_at: None,
                    reviewers: vec![],
                    labels: vec![],
                    checks,
                    viewer: None,
                    base_comparison: None,
                    behind_by: None,
                    auto_merge_enabled: None,
                    auto_merge_method: None,
                    merge_queue_removal: None,
                    maintainer_can_modify: None,
                },
            })))
        }
    }
}

/// Linked issues for the demo threads: `(number, title)`.
fn demo_issues(issues: &[(u64, &str)]) -> ThreadIssues {
    ThreadIssues {
        links: issues
            .iter()
            .map(|(number, title)| IssueRef {
                id: crate::model::issues::issue_id(
                    "github",
                    "github.com",
                    "pingdotgg/t3code",
                    &number.to_string(),
                ),
                tracker: "github".into(),
                host: "github.com".into(),
                scope: "pingdotgg/t3code".into(),
                key: number.to_string(),
                project_id: ProjectId::new("p-kiln"),
                url: format!("https://github.com/pingdotgg/t3code/issues/{number}"),
                display_key: format!("#{number}"),
                title: (*title).into(),
            })
            .collect(),
    }
}

/// What reading a demo issue says: odd numbers are open, even ones completed, multiples of
/// three not planned.
fn demo_issue_status(link: &IssueRef) -> IssueStatus {
    let number: u64 = link.key.parse().unwrap_or(0);
    let (state, tone) = if number.is_multiple_of(3) {
        ("Not planned", IssueTone::Stopped)
    } else if number.is_multiple_of(2) {
        ("Completed", IssueTone::Completed)
    } else {
        ("Open", IssueTone::Open)
    };
    IssueStatus {
        state: state.into(),
        tone,
        title: link.title.clone(),
        author: Some("juliusmarminge".into()),
        comment_count: number % 7,
        created_at: "2026-11-30T14:43:12Z".into(),
        scope: link.scope.clone(),
    }
}

/// A small but representative world: a local environment with two projects
/// (one with a long thread to exercise the virtualized transcript) and a
/// remote environment.
pub fn demo_snapshot(now: DateTime<Utc>) -> Snapshot {
    let mins = |m: i64| now - chrono::Duration::minutes(m);
    let codex = ModelSelection::new(ProviderKind::Codex, "gpt-5.5-codex");
    let claude = ModelSelection::new(ProviderKind::ClaudeAgent, "claude-opus-5-5");
    let shell =
        |id: &str, project: &str, title: &str, updated: i64, model: &ModelSelection| ThreadShell {
            id: ThreadId::new(id),
            project_id: ProjectId::new(project),
            title: title.into(),
            session: Some(SessionStatus::Ready),
            has_pending_approval: false,
            last_error: None,
            created_at: mins(updated + 30),
            updated_at: mins(updated),
            branch: None,
            worktree_path: None,
            model: model.clone(),
            runtime_mode: RuntimeMode::FullAccess,
            archived: false,
            activity: ThreadActivity::default(),
            pull_requests: Default::default(),
            issues: Default::default(),
            lineage: Default::default(),
        };

    let mut sidebar_thread = shell(
        "t-sidebar",
        "p-kiln",
        "Port the sidebar to GPUI",
        2,
        &claude,
    );
    sidebar_thread.branch = Some("kiln/ui1-gpui-app-shell".into());
    sidebar_thread.worktree_path = Some("~/.t3/worktrees/kiln/ui1".into());
    sidebar_thread.runtime_mode = RuntimeMode::ApprovalRequired;
    sidebar_thread.has_pending_approval = true;
    sidebar_thread.activity.running_subagent_count = Some(4);

    sidebar_thread.pull_requests = demo_pull_requests(&[(482, PullRequestState::Open)]);
    sidebar_thread.issues =
        demo_issues(&[(481, "Sidebar rows lose their unread dot after a restart")]);

    let mut dogfood = shell("t-dogfood", "p-kiln", "Ship DOG1", 1, &claude);
    dogfood.session = Some(SessionStatus::Running);
    let mut flaky = shell("t-flaky", "p-kiln", "Fix flaky checkpoint test", 5, &codex);
    flaky.session = Some(SessionStatus::Running);
    flaky.branch = Some("kiln/fix-flaky-checkpoint".into());

    let mut diff = shell(
        "t-diff",
        "p-kiln",
        "Add a side-by-side diff view",
        48,
        &codex,
    );
    diff.pull_requests = demo_pull_requests(&[(477, PullRequestState::Draft)]);
    diff.issues = demo_issues(&[
        (470, "Show diffs side by side"),
        (471, "Diff view loses scroll position"),
    ]);
    diff.session = Some(SessionStatus::Error);
    diff.last_error = Some("Provider exited with status 1".into());

    let mut archived = shell(
        "t-old",
        "p-kiln",
        "GPUI + libghostty spike",
        60 * 26,
        &claude,
    );
    archived.archived = true;

    // What the sidebar's shelves and *Done* tag are for: a run in progress, a finished run nobody
    // has looked at, and a thread put away.
    let mut bench = shell("t-bench", "p-kiln", "Benchmark the diff parser", 3, &codex);
    bench.session = Some(SessionStatus::Running);
    bench.activity.run_requested_at = Some(mins(3));
    bench.activity.last_user_message_at = Some(mins(3));
    let mut review = shell(
        "t-review",
        "p-kiln",
        "Review the migration plan",
        12,
        &claude,
    );
    review.activity.run_requested_at = Some(mins(40));
    review.activity.run_completed_at = Some(mins(33));
    review.activity.last_visited_at = Some(mins(40));
    let mut put_away = shell(
        "t-rename",
        "p-t3code",
        "Rename the store crate",
        60 * 30,
        &codex,
    );
    put_away.activity.settled = true;
    put_away.activity.settled_at = Some(mins(60 * 29));
    // A thread in a worktree of its own with two finished turns, each with its changed files:
    // what "edit from here" and "view diff" are for.
    review.worktree_path = Some("~/.t3/worktrees/kiln/migration".into());
    review.branch = Some("kiln/migration-plan".into());
    let long = shell(
        "t-long",
        "p-t3code",
        "Read through the orchestration engine",
        90,
        &claude,
    );
    let relay = shell(
        "t-relay",
        "p-t3code",
        "Explain the relay pairing flow",
        60 * 5,
        &codex,
    );
    let mut remote = shell(
        "t-remote",
        "p-api",
        "Bump tokio and fix warnings",
        15,
        &codex,
    );
    remote.branch = Some("chore/tokio-bump".into());

    // The sidebar thread’s Subagents tree.
    let task_of = |id: &str, parent: &str, title: &str, model: &ModelSelection| {
        let mut task = shell(id, "p-kiln", title, 4, model);
        task.lineage = Lineage {
            parent: Some(ThreadId::new(parent)),
            subagent: true,
            ..Default::default()
        };
        task
    };
    let mut task_layout = task_of(
        "t-task-layout",
        "t-sidebar",
        "Audit the sidebar row layout",
        &codex,
    );
    task_layout.session = Some(SessionStatus::Running);
    task_layout.activity.run_started_at = Some(mins(4));
    let mut task_tests = task_of(
        "t-task-tests",
        "t-sidebar",
        "Write the thread list tests",
        &ModelSelection::new(ProviderKind::ClaudeAgent, "claude-sonnet-5-5"),
    );
    task_tests.activity.run_started_at = Some(mins(8));
    task_tests.activity.run_completed_at = Some(mins(6));
    let mut task_composer = task_of("t-task-composer", "t-sidebar", "Port the composer", &codex);
    task_composer.session = Some(SessionStatus::Error);
    task_composer.activity.run_started_at = Some(mins(9));
    task_composer.activity.run_completed_at = Some(mins(4));
    task_composer.last_error = Some("Provider exited with status 1".into());
    let mut task_nested = task_of(
        "t-task-nested",
        "t-task-layout",
        "Measure row heights at 3 widths",
        &codex,
    );
    task_nested.session = Some(SessionStatus::Running);
    task_nested.activity.run_started_at = Some(mins(2));

    let item = |id: &str, kind: ItemKind| TranscriptItem {
        turn: Default::default(),
        id: ItemId::new(id),
        created_at: now,
        kind,
    };

    let sidebar_items = vec![
        item(
            "s1",
            ItemKind::UserMessage {
                text: "Build the GPUI app shell: sidebar with environments → projects → threads, \
                       a transcript and a composer. Keep the view-model pure."
                    .into(),
                attachments: Vec::new(), context: Vec::new(),
            },
        ),
        item(
            "s2",
            ItemKind::Plan {
                steps: vec![
                    PlanStep {
                        text: "Define the view-model and backend seam".into(),
                        status: PlanStepStatus::Completed,
                    },
                    PlanStep {
                        text: "Render sidebar, transcript and composer".into(),
                        status: PlanStepStatus::InProgress,
                    },
                    PlanStep {
                        text: "Screenshot light and dark themes".into(),
                        status: PlanStepStatus::Pending,
                    },
                ],
            },
        ),
        item(
            "s3",
            ItemKind::ToolCall {
                call: ToolCallKind::Dynamic {
                    tool_name: "Read".into(),
                    input: serde_json::json!({"file_path": "crates/kiln-app/src/model/mod.rs"}),
                    output: None,
                },
                name: "Read".into(),
                summary: "crates/kiln-app/src/model/mod.rs".into(),
                status: ToolStatus::Completed,
                detail: "//! The view-model: UI-agnostic application state for the desktop shell.\n\
                         pub struct AppState { … }"
                    .into(),
            },
        ),
        item(
            "s4",
            ItemKind::AssistantMessage {
                markdown: "The view-model is in place. `AppState::apply` folds backend updates \
                           into environments → projects → threads, and intents return a `Command`:\n\n\
                           ```rust\nlet cmd = state.submit_composer(Utc::now());\nif let Some(cmd) = cmd {\n    backend.execute(cmd);\n}\n```\n\n\
                           Next I'll render the **sidebar**. A few notes:\n\n\
                           1. Threads sort by `updated_at`, newest first.\n\
                           2. Archived threads hide behind a toggle.\n\
                           3. Status dots follow T3's precedence: *approval → running → error*.\n\n\
                           The width clamp is in `crates/kiln-app/src/ui/mod.rs:8`; the rest is in \
                           [the plan](docs/PLAN.md#L3) and `/etc/hosts` stays plain."
                    .into(),
                streaming: false,
            },
        ),
        item(
            "s5",
            ItemKind::ToolCall {
                call: ToolCallKind::Command {
                    command: "cargo clippy -p kiln-app -- -D warnings".into(),
                },
                name: "Bash".into(),
                summary: "cargo clippy -p kiln-app -- -D warnings".into(),
                status: ToolStatus::Failed,
                detail: "error: unused import: `HashSet`\n --> crates/kiln-app/src/ui/mod.rs:8:24".into(),
            },
        ),
        item(
            "s6",
            ItemKind::Approval {
                request_id: RequestId::new("req-demo"),
                summary: "Run command: cargo test -p kiln-app".into(),
                detail: "$ cargo test -p kiln-app".into(),
                app_name: None,
                options: Vec::new(),
                state: ApprovalState::Pending,
                unanswerable: None,
                by_subagent: false,
            },
        ),
    ];

    let flaky_items = vec![
        item(
            "f1",
            ItemKind::UserMessage {
                text: "checkpoint::restore_roundtrip fails ~1 in 20 runs on Linux. Find out why."
                    .into(),
                attachments: Vec::new(), context: Vec::new(),
            },
        ),
        item(
            "f2",
            ItemKind::ToolCall {
                call: Default::default(),
                name: "Bash".into(),
                summary: "for i in $(seq 50); do cargo test -p kiln-git restore; done".into(),
                status: ToolStatus::Completed,
                detail: String::new(),
            },
        ),
        item(
            "f3",
            ItemKind::Question {
                request_id: RequestId::new("req-question"),
                state: QuestionState::Pending,
                by_message: false,
                unanswerable: None,
                by_subagent: false,
                answers: Vec::new(),
                questions: vec![
                    Question {
                        id: "strategy".into(),
                        header: "Fix strategy".into(),
                        question: "The race is between the hidden-ref write and the worktree reset. How should I fix it?".into(),
                        options: vec![
                            QuestionOption {
                                label: "Serialize with a lock".into(),
                                description: "Take a per-repo lock around both steps (small, safe).".into(),
                                value: Some("lock".into()),
                            },
                            QuestionOption {
                                label: "Make the ref write atomic".into(),
                                description: "Write to a temp ref and rename it into place.".into(),
                                value: Some("atomic".into()),
                            },
                        ],
                        multi_select: false,
                        allow_custom_answer: None,
                        initial_answer: None,
                        required: None,
                    },
                    Question {
                        id: "extras".into(),
                        header: "Extras".into(),
                        question: "Anything else to include?".into(),
                        options: vec![
                            QuestionOption {
                                label: "Regression test".into(),
                                description: "Loop the restore test 200 times in CI.".into(),
                                value: None,
                            },
                            QuestionOption {
                                label: "Changelog entry".into(),
                                description: String::new(),
                                value: None,
                            },
                        ],
                        multi_select: true,
                        allow_custom_answer: None,
                        initial_answer: None,
                        required: Some(false),
                    },
                ],
            },
        ),
    ];

    let diff_items = vec![
        item(
            "d1",
            ItemKind::UserMessage {
                text: "Add a side-by-side diff view for checkpoints.".into(),
                attachments: Vec::new(), context: Vec::new(),
            },
        ),
        item(
            "d2",
            ItemKind::Error {
                message: "Provider exited with status 1: authentication expired. Run `codex login` and retry."
                    .into(),
                usage_limit: None,
            },
        ),
    ];

    let changes = |id: &str, turn: u64, files: &[(&str, u64, u64)]| {
        item(
            id,
            ItemKind::TurnChanges(TurnChanges {
                turn,
                total_files: files.len() as u64,
                additions: files.iter().map(|f| f.1).sum(),
                deletions: files.iter().map(|f| f.2).sum(),
                files: files
                    .iter()
                    .map(|(path, additions, deletions)| ChangedFile {
                        path: (*path).into(),
                        additions: *additions,
                        deletions: *deletions,
                    })
                    .collect(),
            }),
        )
    };
    // What a day of developing in the app itself looks like: a background run reporting back, a
    // thread link, an image the agent made, a compaction, a send_to_user draft, a secret card.
    let screenshot = format!(
        "{}/../../docs/reference/img/files-image-png.png",
        env!("CARGO_MANIFEST_DIR")
    );
    let dogfood_items = vec![
        item(
            "g1",
            ItemKind::UserMessage {
                text: "Run the workspace tests in the background and tell me when they finish."
                    .into(),
                attachments: Vec::new(), context: Vec::new(),
            },
        ),
        item(
            "g2",
            ItemKind::AssistantMessage {
                markdown: "Started `cargo test --workspace --no-fail-fast` in the background.".into(),
                streaming: false,
            },
        ),
        item(
            "g3",
            ItemKind::Notice {
                text: "Command \"cargo test --workspace\" finished (exit 0)".into(),
                tone: NoticeTone::Info,
                notification: true,
            },
        ),
        item(
            "g4",
            ItemKind::AssistantMessage {
                markdown: format!(
                    "All 3,412 tests pass. The flaky one is tracked in \
                     [Fix flaky checkpoint test](t3-thread://v2/env-local/t-flaky).\n\n\
                     Here is the image viewer as it renders now:\n\n![The image viewer]({screenshot})"
                ),
                streaming: false,
            },
        ),
        item(
            "g5",
            ItemKind::Notice {
                text: "Context compacted 39.3K → 10.7K tokens".into(),
                tone: NoticeTone::Info,
                notification: false,
            },
        ),
        item(
            "g6",
            ItemKind::AssistantMessage {
                markdown: "## Draft release note\n\n- Background tasks wake the thread when they finish.\n- Thread links open the thread they name.".into(),
                streaming: false,
            },
        ),
        item(
            "g7",
            ItemKind::SecretRequest(SecretCard {
                turn_item_id: "g7".into(),
                label: "GitHub token".into(),
                reason: "To push the branch and open the pull request.".into(),
                url: Some("https://github.com/settings/tokens".into()),
                to_file: true,
                fields: vec![SecretCardField {
                    name: None,
                    label: "GitHub token".into(),
                    placeholder: Some("ghp_…".into()),
                    secret: true,
                }],
                status: SecretCardStatus::Pending,
            }),
        ),
        item(
            "g8",
            ItemKind::HtmlRender(kiln_html::HtmlRenderReference {
                attachment_id: "demo-weekly-test-runs-html".into(),
                title: "Weekly test runs".into(),
                height: 280,
                heights: None,
            }),
        ),
        item(
            "g9",
            ItemKind::McpSignIn(crate::model::McpSignInCard {
                server: "linear".into(),
            }),
        ),
    ];

    // A settled thread whose turns fold as T3's do: each shows its prompt, "Worked for …" and its
    // final answer; inside, tool calls grouped under a summary and a delegated task's card.
    let at_secs = |run_start: i64, s: i64| mins(run_start) + chrono::Duration::seconds(s);
    let turn_item = |id: &str, run: &str, at: DateTime<Utc>, kind: ItemKind| TranscriptItem {
        id: ItemId::new(id),
        created_at: at,
        turn: TurnRef {
            run_id: Some(run.into()),
            updated_at: Some(at),
        },
        kind,
    };
    let bash = |command: &str, output: &str| ItemKind::ToolCall {
        name: "Bash".into(),
        summary: command.into(),
        status: ToolStatus::Completed,
        detail: format!("$ {command}\n\n{output}"),
        call: ToolCallKind::Command {
            command: command.into(),
        },
    };
    let dynamic =
        |name: &str, input: serde_json::Value, output: serde_json::Value| ItemKind::ToolCall {
            name: name.into(),
            summary: input.to_string(),
            status: ToolStatus::Completed,
            detail: serde_json::to_string_pretty(&output).unwrap_or_default(),
            call: ToolCallKind::Dynamic {
                tool_name: name.into(),
                input,
                output: Some(output),
            },
        };
    let edit = |path: &str| ItemKind::ToolCall {
        name: "Edit".into(),
        summary: path.into(),
        status: ToolStatus::Completed,
        detail: path.into(),
        call: ToolCallKind::FileChange { path: path.into() },
    };
    let review_items = vec![
        turn_item(
            "r1",
            "run-r1",
            at_secs(40, 0),
            ItemKind::UserMessage {
                text: "Draft the migration plan for the orchestration tables.".into(),
                attachments: Vec::new(),
                context: Vec::new(),
            },
        ),
        turn_item(
            "r1a",
            "run-r1",
            at_secs(40, 4),
            ItemKind::AssistantMessage {
                markdown: "Reading the current schema and the earlier orchestration notes first."
                    .into(),
                streaming: false,
            },
        ),
        turn_item(
            "r1b",
            "run-r1",
            at_secs(40, 6),
            bash(
                "rg -n \"CREATE TABLE\" crates/kiln-store/src",
                "crates/kiln-store/src/schema.rs:12:CREATE TABLE events (",
            ),
        ),
        turn_item(
            "r1c",
            "run-r1",
            at_secs(40, 9),
            bash("sqlite3 .kiln/state.db .schema", "CREATE TABLE events (…);"),
        ),
        turn_item(
            "r1d",
            "run-r1",
            at_secs(40, 15),
            dynamic(
                "mcp__t3-code__t3_thread_read",
                serde_json::json!({"threadId": "t-flaky"}),
                serde_json::json!({"threadId": "t-flaky", "messages": []}),
            ),
        ),
        turn_item(
            "r1e",
            "run-r1",
            at_secs(40, 20),
            dynamic(
                "mcp__t3-code__delegate_task",
                serde_json::json!({"title": "Measure row heights at 3 widths", "prompt": "…"}),
                serde_json::json!({"taskId": "task-layout"}),
            ),
        ),
        turn_item(
            "r1f",
            "run-r1",
            at_secs(40, 21),
            ItemKind::Task(TaskCard {
                subagent_id: "task-layout".into(),
                title: "Measure row heights at 3 widths".into(),
                status: SubagentStatus::Completed,
                child: Some(ThreadId::new("t-task-layout")),
                app_owned: true,
                started_at: Some(at_secs(40, 21)),
                completed_at: Some(at_secs(40, 21) + chrono::Duration::seconds(134)),
                detail: Some("Rows measure 38, 44 and 52px; no wrapping below 600px.".into()),
            }),
        ),
        turn_item("r1g", "run-r1", at_secs(40, 160), edit("docs/migration.md")),
        turn_item(
            "r2",
            "run-r1",
            at_secs(33, 0),
            ItemKind::AssistantMessage {
                markdown: "I wrote the plan to `docs/migration.md`: four steps, each reversible."
                    .into(),
                streaming: false,
            },
        ),
        changes("r3", 1, &[("docs/migration.md", 48, 0)]),
        turn_item(
            "r4",
            "run-r2",
            at_secs(20, 0),
            ItemKind::UserMessage {
                text: "Add a rollback section and link it from the README.".into(),
                attachments: Vec::new(),
                context: Vec::new(),
            },
        ),
        turn_item("r4a", "run-r2", at_secs(20, 3), edit("docs/migration.md")),
        turn_item("r4b", "run-r2", at_secs(20, 5), edit("README.md")),
        turn_item(
            "r4c",
            "run-r2",
            at_secs(20, 8),
            bash(
                "cargo test -p kiln-store migration",
                "test result: ok. 12 passed",
            ),
        ),
        turn_item(
            "r5",
            "run-r2",
            at_secs(20, 23),
            ItemKind::AssistantMessage {
                markdown: "Added **Rollback** to the plan and a link from the README.".into(),
                streaming: false,
            },
        ),
        changes(
            "r6",
            2,
            &[("docs/migration.md", 17, 2), ("README.md", 1, 0)],
        ),
    ];
    let review_checkpoints = ThreadCheckpoints {
        turns: vec![1, 2],
        reverts: [
            (
                ItemId::new("r1"),
                RevertPoint {
                    turn: 0,
                    checkpoint_id: "demo:0".into(),
                    scope_id: "demo".into(),
                    files_restorable: true,
                },
            ),
            (
                ItemId::new("r4"),
                RevertPoint {
                    turn: 1,
                    checkpoint_id: "demo:1".into(),
                    scope_id: "demo".into(),
                    files_restorable: true,
                },
            ),
        ]
        .into(),
    };
    let mut long_items = Vec::new();
    for i in 0..150 {
        long_items.push(item(
            &format!("l{i}u"),
            ItemKind::UserMessage {
                text: format!(
                    "Question {}: what does step {} of the engine do?",
                    i + 1,
                    i + 1
                ),
                attachments: Vec::new(),
                context: Vec::new(),
            },
        ));
        long_items.push(item(
            &format!("l{i}a"),
            ItemKind::AssistantMessage {
                markdown: format!(
                    "Step {} **decides** the next command, then appends its events. See `decider.ts`.",
                    i + 1
                ),
                streaming: false,
            },
        ));
    }

    let mut snapshot = Snapshot {
        environments: vec![
            Environment {
                id: EnvironmentId::new("env-local"),
                label: "This Mac".into(),
                kind: EnvironmentKind::Local,
                connection: ConnectionState::Connected,
                scratch_root: None,
                pull_request_watch: true,
                pull_request_checks: true,
                telegram: false,
                terminal_threads: None,
                scheduled_tasks: crate::model::TaskSupport {
                    once: true,
                    thread_modes: true,
                },
            },
            Environment {
                id: EnvironmentId::new("env-devbox"),
                label: "devbox".into(),
                kind: EnvironmentKind::Remote,
                connection: ConnectionState::Connected,
                scratch_root: None,
                pull_request_watch: false,
                pull_request_checks: true,
                telegram: false,
                terminal_threads: None,
                scheduled_tasks: crate::model::TaskSupport {
                    once: true,
                    thread_modes: true,
                },
            },
        ],
        project_lists: vec![
            EnvironmentId::new("env-local"),
            EnvironmentId::new("env-devbox"),
        ],
        projects: vec![
            Project {
                id: ProjectId::new("p-kiln"),
                environment_id: EnvironmentId::new("env-local"),
                name: "kiln".into(),
                workspace_root: "~/projects/kiln".into(),
                archived: false,
                repository_key: Some("github.com/acme/kiln".into()),
                repository_name: None,
                repository_at_root: true,
                default_workspace: None,
                pinned: false,
                settings: Default::default(),
            },
            Project {
                id: ProjectId::new("p-t3code"),
                environment_id: EnvironmentId::new("env-local"),
                name: "t3code".into(),
                workspace_root: "~/projects/reference/t3code".into(),
                archived: false,
                repository_key: None,
                repository_name: None,
                repository_at_root: false,
                default_workspace: None,
                pinned: false,
                settings: Default::default(),
            },
            Project {
                id: ProjectId::new("p-api"),
                environment_id: EnvironmentId::new("env-devbox"),
                name: "api-server".into(),
                workspace_root: "/srv/api-server".into(),
                archived: false,
                repository_key: None,
                repository_name: None,
                repository_at_root: false,
                default_workspace: None,
                pinned: false,
                settings: Default::default(),
            },
        ],
        threads: vec![
            sidebar_thread,
            flaky,
            bench,
            review,
            put_away,
            diff,
            archived,
            long,
            relay,
            remote,
            task_layout,
            task_tests,
            task_composer,
            task_nested,
        ],
        transcripts: vec![
            (
                ThreadId::new("t-sidebar"),
                sidebar_items.into_iter().map(Arc::new).collect(),
            ),
            (
                ThreadId::new("t-flaky"),
                flaky_items.into_iter().map(Arc::new).collect(),
            ),
            (
                ThreadId::new("t-diff"),
                diff_items.into_iter().map(Arc::new).collect(),
            ),
            (
                ThreadId::new("t-long"),
                long_items.into_iter().map(Arc::new).collect(),
            ),
            (
                ThreadId::new("t-review"),
                review_items.into_iter().map(Arc::new).collect(),
            ),
        ],
        checkpoints: vec![(ThreadId::new("t-review"), review_checkpoints)],
        catalogs: vec![(EnvironmentId::new("env-local"), demo_catalog())],
    };
    // DOG1's screenshot thread; opt-in so the demo the UI tests drive stays as it was.
    if std::env::var_os("KILN_DEMO_DOG1").is_some() {
        snapshot.threads.insert(0, dogfood);
        snapshot.transcripts.push((
            ThreadId::new("t-dogfood"),
            dogfood_items.into_iter().map(Arc::new).collect(),
        ));
    }
    snapshot
}

/// The subagent rows the sidebar thread's projection would list besides its delegated tasks: a
/// native subagent (no thread of its own) and a task a linked machine runs.
pub fn demo_linked_transcript(with_earlier: bool) -> Vec<TranscriptItem> {
    let at = |minutes: i64| Utc::now() - chrono::Duration::minutes(minutes);
    let mut items = Vec::new();
    if with_earlier {
        items.push(TranscriptItem {
            turn: Default::default(),
            id: ItemId::new("linked-0"),
            created_at: at(9),
            kind: ItemKind::UserMessage {
                text: "Set up the benchmark harness on this machine first.".into(),
                attachments: Vec::new(),
                context: Vec::new(),
            },
        });
        items.push(TranscriptItem {
            turn: Default::default(),
            id: ItemId::new("linked-0b"),
            created_at: at(8),
            kind: ItemKind::AssistantMessage {
                markdown: "The harness builds. I'll run the suite next.".into(),
                streaming: false,
            },
        });
    }
    items.push(TranscriptItem {
        turn: Default::default(),
        id: ItemId::new("linked-1"),
        created_at: at(6),
        kind: ItemKind::UserMessage {
            text: "Run the benchmarks on the devbox and report anything slower than main.".into(),
            attachments: Vec::new(),
            context: Vec::new(),
        },
    });
    items.push(TranscriptItem {
        turn: Default::default(),
        id: ItemId::new("linked-2"),
        created_at: at(5),
        kind: ItemKind::ToolCall {
            call: Default::default(),
            name: "Bash".into(),
            summary: "cargo bench --workspace".into(),
            status: ToolStatus::Running,
            detail: "   Compiling kiln-domain v0.1.0\n    Finished bench [optimized] target(s) in 41.2s\n     Running benches/orchestrate.rs".into(),
        },
    });
    items.push(TranscriptItem {
        turn: Default::default(),
        id: ItemId::new("linked-3"),
        created_at: at(2),
        kind: ItemKind::AssistantMessage {
            markdown: "Two of eleven benchmarks are slower than `main`:\n\n- `orchestrate/decide` +4.1%\n- `projection/apply` +2.8%\n\nStill running the store benchmarks.".into(),
            streaming: false,
        },
    });
    items
}

pub fn demo_tasks() -> Vec<Task> {
    vec![
        Task {
            id: "native-explore".into(),
            title: "Explore: who calls the sidebar builder".into(),
            child: None,
            provider: Some(ProviderKind::ClaudeAgent),
            instance_id: Some("claudeAgent".into()),
            model: Some("claude-opus-5-5".into()),
            model_label: None,
            status: TaskStatus::Done,
            native: true,
            machine: None,
            tree: crate::model::TaskTreeInfo {
                completed_at: Some(Utc::now() - chrono::Duration::minutes(7)),
                updated_at: Some(Utc::now() - chrono::Duration::minutes(7)),
                ..Default::default()
            },
            depth: 0,
            child_count: 0,
            remote: None,
            started_at: Some(Utc::now() - chrono::Duration::minutes(9)),
            detail: Some(TaskDetail {
                prompt: "Find every caller of the sidebar builder and report which crate and \
                    function each one sits in. Read only; change nothing."
                    .into(),
                progress: Some("Searched the workspace for `build_sidebar`".into()),
                result: Some(
                    "Three call sites, all in ui/sidebar.rs:\n\n- `render_sidebar` builds it once \
                     per frame\n- `select_offset` reads the navigation order\n- the palette asks \
                     for the list of listed threads"
                        .into(),
                ),
            }),
        },
        Task {
            id: "remote-bench".into(),
            title: "Run the benchmarks on the devbox".into(),
            child: None,
            provider: Some(ProviderKind::Codex),
            instance_id: Some("codex".into()),
            model: Some("gpt-5.5-codex".into()),
            model_label: None,
            status: TaskStatus::Working,
            native: false,
            machine: None,
            tree: Default::default(),
            depth: 0,
            child_count: 0,
            remote: Some(RemoteTask {
                environment_id: "env-devbox".into(),
                thread_id: "far-bench".into(),
                label: None,
            }),
            started_at: Some(Utc::now() - chrono::Duration::minutes(2)),
            detail: None,
        },
        // A machine the demo pretends is not answering.
        Task {
            id: "remote-offline".into(),
            title: "Profile the indexer on the build box".into(),
            child: None,
            provider: Some(ProviderKind::ClaudeAgent),
            instance_id: Some("claudeAgent".into()),
            model: Some("claude-sonnet-5-5".into()),
            model_label: None,
            status: TaskStatus::Working,
            native: false,
            machine: None,
            tree: Default::default(),
            depth: 0,
            child_count: 0,
            remote: Some(RemoteTask {
                environment_id: "env-offline".into(),
                thread_id: "far-profile".into(),
                label: Some("Build box".into()),
            }),
            started_at: Some(Utc::now() - chrono::Duration::minutes(4)),
            detail: None,
        },
    ]
}

/// A server-style provider list: Claude with effort + fast mode, Codex, and a broken instance.
fn demo_catalog() -> Catalog {
    let effort = serde_json::json!({
        "id": "effort", "label": "Effort", "type": "select",
        "options": [{"id": "low", "label": "Low"}, {"id": "medium", "label": "Medium", "isDefault": true},
                    {"id": "high", "label": "High"}]
    });
    let fast = serde_json::json!({"id": "fastMode", "label": "Fast mode", "type": "boolean"});
    let model = |slug: &str, name: &str, default: bool, opts: &[&serde_json::Value]| {
        serde_json::json!({
            "slug": slug, "name": name, "isCustom": false, "isDefault": default,
            "capabilities": {"optionDescriptors": opts}
        })
    };
    Catalog::from_wire(&[
        serde_json::json!({
            "instanceId": "claudeAgent", "driver": "claudeAgent", "displayName": "Claude",
            "enabled": true, "installed": true, "status": "ready",
            "supportsConversationRollback": true,
            "auth": {"status": "authenticated", "email": "dev@example.com"},
            "usageLimits": {
                "checkedAt": (Utc::now() - chrono::Duration::minutes(2)).to_rfc3339(),
                "windows": [
                    {"id": "five_hour", "kind": "session", "label": "Session", "usedPercent": 71.0,
                     "resetsAt": (Utc::now() + chrono::Duration::minutes(143)).to_rfc3339(),
                     "windowDurationMins": 300},
                    {"id": "seven_day", "kind": "weekly", "label": "Weekly", "usedPercent": 10.0,
                     "resetsAt": (Utc::now() + chrono::Duration::days(6)).to_rfc3339(),
                     "windowDurationMins": 10_080},
                    {"id": "seven_day_fable_5", "kind": "weekly", "label": "Weekly · Fable 5",
                     "usedPercent": 92.0,
                     "resetsAt": (Utc::now() + chrono::Duration::days(3)).to_rfc3339(),
                     "windowDurationMins": 10_080}
                ]
            },
            "slashCommands": [
                {"name": "usage-limits", "description": "Show this provider's usage limits"},
                {"name": "compact", "description": "Summarize the conversation and reduce context usage"},
                {"name": "context", "description": "Show what is using the context window"},
                {"name": "cost", "description": "Show token usage and cost for this session"},
                {"name": "init", "description": "Create a CLAUDE.md file for this project"},
                {"name": "review", "description": "Review a pull request"}
            ],
            "skills": [
                {"name": "tdd", "description": "Test-driven development: red, green, refactor",
                 "path": "/skills/tdd/SKILL.md", "scope": "user", "enabled": true},
                {"name": "code-review", "description": "Review the changes since a fixed point",
                 "path": "/skills/code-review/SKILL.md", "scope": "user", "enabled": true}
            ],
            "models": [
                model("claude-opus-5-5", "Claude Opus 5.5", true, &[&effort, &fast]),
                model("claude-sonnet-5-5", "Claude Sonnet 5.5", false, &[&effort]),
                model("claude-haiku-5-5", "Claude Haiku 5.5", false, &[]),
            ]
        }),
        serde_json::json!({
            "instanceId": "codex", "driver": "codex", "displayName": "Codex",
            "enabled": true, "installed": true, "status": "ready",
            "auth": {"status": "authenticated", "email": "dev@example.com"},
            "usageLimits": {
                "checkedAt": (Utc::now() - chrono::Duration::minutes(4)).to_rfc3339(),
                "windows": [
                    {"id": "weekly", "kind": "weekly", "label": "Weekly", "usedPercent": 38.0,
                     "resetsAt": (Utc::now() + chrono::Duration::days(4)).to_rfc3339(),
                     "windowDurationMins": 10_080}
                ]
            },
            "models": [model("gpt-5.5-codex", "GPT-5.5 Codex", true, &[&effort]),
                       model("gpt-5.5", "GPT-5.5", false, &[&effort])]
        }),
        serde_json::json!({
            "instanceId": "antigravity", "driver": "antigravity", "displayName": "Antigravity",
            "enabled": true, "installed": false, "status": "error",
            "message": "Antigravity is not installed",
            "models": [model("gemini-3-pro", "Gemini 3 Pro", true, &[])]
        }),
    ])
}

/// A small realistic diff for the demo backend.
pub const DEMO_DIFF: &str = "\
diff --git a/crates/kiln-app/src/ui/sidebar.rs b/crates/kiln-app/src/ui/sidebar.rs
index 3f2a1b0..9c4d7e1 100644
--- a/crates/kiln-app/src/ui/sidebar.rs
+++ b/crates/kiln-app/src/ui/sidebar.rs
@@ -1,8 +1,9 @@
 //! Left sidebar: environment headers → collapsible projects → thread rows.
 
 use chrono::{DateTime, Utc};
-use gpui_kit::component::{Icon, IconName};
+use gpui_kit::component::{Icon, IconName, Sizable as _};
 use gpui_kit::*;
+use gpui_kit::prelude::FluentBuilder as _;
 
 use super::{NewThread, Workspace};
 use crate::model::{ConnectionState, EnvironmentKind, ThreadShell};
@@ -42,7 +43,7 @@ impl Workspace {
         let mut list = div()
             .id(\"sidebar-scroll\")
             .flex()
-            .flex_col()
+            .flex_col().gap_1()
             .flex_1()
             .min_h_0()
             .overflow_y_scroll();
diff --git a/crates/kiln-app/src/model/diff.rs b/crates/kiln-app/src/model/diff.rs
new file mode 100644
index 0000000..a1b2c3d
--- /dev/null
+++ b/crates/kiln-app/src/model/diff.rs
@@ -0,0 +1,6 @@
+//! Unified diff text → files, hunks and lines.
+
+pub fn parse(text: &str) -> Vec<FileDiff> {
+    let mut files = Vec::new();
+    files
+}
diff --git a/docs/old-notes.md b/docs/old-notes.md
deleted file mode 100644
index 7e8f9a0..0000000
--- a/docs/old-notes.md
+++ /dev/null
@@ -1,2 +0,0 @@
-# Old notes
-Superseded by PLAN.md.
";

/// Settings → Providers in the demo: Claude signed in, a second Claude with its own config dir
/// and a secret, Codex missing and Antigravity off.
fn demo_provider_settings() -> crate::model::providers::ProviderSettings {
    let now = Utc::now().to_rfc3339();
    let models = serde_json::json!([
        {"slug": "claude-sonnet-5-5", "name": "Claude Sonnet 5.5", "isCustom": false, "isDefault": true},
        {"slug": "claude-opus-5-5", "name": "Claude Opus 5.5", "isCustom": false}
    ]);
    crate::model::providers::ProviderSettings::from_config(
        &serde_json::json!({"providerInstances": {
            "claudeAgent_work": {"driver": "claudeAgent", "displayName": "Claude (work)",
                "environment": [
                    {"name": "ANTHROPIC_API_KEY", "value": "", "sensitive": true, "valueRedacted": true},
                    {"name": "DISABLE_TELEMETRY", "value": "1", "sensitive": false}],
                "config": {"homePath": "~/.claude-work", "launchArgs": "--chrome",
                           "customModels": ["claude-next"]}},
            "antigravity": {"driver": "antigravity", "enabled": false}}}),
        &[
            serde_json::json!({"instanceId": "claudeAgent", "driver": "claudeAgent",
                "displayName": "Claude", "enabled": true, "installed": true,
                "version": "2.1.332", "status": "ready", "checkedAt": now,
                "auth": {"status": "authenticated", "email": "dev@example.com",
                         "label": "Claude Max Subscription"},
                "models": models}),
            serde_json::json!({"instanceId": "claudeAgent_work", "driver": "claudeAgent",
                "displayName": "Claude (work)", "enabled": true, "installed": true,
                "version": "2.1.332", "status": "ready", "checkedAt": now,
                "auth": {"status": "authenticated", "type": "apiKey", "label": "Claude API Key"},
                "models": [models[0], {"slug": "claude-next", "name": "claude-next", "isCustom": true}]}),
            serde_json::json!({"instanceId": "codex", "driver": "codex", "displayName": "Codex",
                "enabled": true, "installed": false, "version": null, "status": "error",
                "checkedAt": now, "auth": {"status": "unknown"},
                "message": "Codex CLI (`codex`) was not found on PATH.", "models": []}),
            serde_json::json!({"instanceId": "antigravity", "driver": "antigravity",
                "displayName": "Antigravity", "enabled": false, "installed": false,
                "version": null, "status": "disabled", "checkedAt": now,
                "auth": {"status": "unknown"},
                "message": "Antigravity is disabled in Kiln settings.", "models": []}),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
    }

    #[test]
    fn subscribe_starts_with_a_snapshot() {
        let rt = rt();
        let backend = DemoBackend::new(rt.handle().clone());
        let rx = backend.subscribe();
        assert!(matches!(rx.try_recv(), Ok(Update::Snapshot(s)) if s.threads.len() == 14));
    }

    #[test]
    fn a_sent_message_runs_a_fake_turn_to_ready_through_app_state() {
        let rt = rt();
        let backend = DemoBackend::new(rt.handle().clone());
        let rx = backend.subscribe();
        let mut state = AppState::default();
        let drain = |state: &mut AppState| {
            while let Ok(u) = rx.try_recv() {
                state.apply(u);
            }
        };
        drain(&mut state);
        let tid = ThreadId::new("t-relay");
        let _ = state.select(&tid, Utc::now());
        state.set_draft("hello");
        let cmd = state.submit_composer(Utc::now()).unwrap();
        backend.execute(cmd);
        drain(&mut state);
        assert_eq!(state.thread_status(&tid), Some(ThreadStatus::Running));

        rt.block_on(async { tokio::time::sleep(Duration::from_secs(30)).await });
        drain(&mut state);
        assert_eq!(state.thread_status(&tid), Some(ThreadStatus::Idle));
        let items = state.transcript(&tid).items();
        // user message (deduped echo), tool call, assistant reply
        assert_eq!(items.len(), 3, "{items:#?}");
        assert!(
            matches!(&items[2].kind, ItemKind::AssistantMessage { markdown, streaming: false } if markdown.contains("hello from kiln"))
        );
    }

    #[test]
    fn approval_required_turn_blocks_until_approved() {
        let rt = rt();
        let backend = DemoBackend::new(rt.handle().clone());
        let rx = backend.subscribe();
        let mut state = AppState::default();
        let drain = |state: &mut AppState| {
            while let Ok(u) = rx.try_recv() {
                state.apply(u);
            }
        };
        drain(&mut state);
        let tid = ThreadId::new("t-relay");
        let _ = state.select(&tid, Utc::now());
        state.set_composer_runtime_mode(RuntimeMode::ApprovalRequired);
        state.set_draft("run the tests");
        backend.execute(state.submit_composer(Utc::now()).unwrap());
        rt.block_on(async { tokio::time::sleep(Duration::from_secs(30)).await });
        drain(&mut state);
        assert_eq!(state.thread_status(&tid), Some(ThreadStatus::Waiting));

        let ItemKind::Approval { request_id, .. } = state.pending_approval().unwrap().kind.clone()
        else {
            unreachable!()
        };
        backend.execute(
            state
                .respond_to_approval(&request_id, ApprovalDecision::Approve)
                .unwrap(),
        );
        rt.block_on(async { tokio::time::sleep(Duration::from_secs(30)).await });
        drain(&mut state);
        assert_eq!(state.thread_status(&tid), Some(ThreadStatus::Idle));
    }

    #[test]
    fn stop_interrupts_a_running_turn() {
        let rt = rt();
        let backend = DemoBackend::new(rt.handle().clone());
        let rx = backend.subscribe();
        let mut state = AppState::default();
        let drain = |state: &mut AppState| {
            while let Ok(u) = rx.try_recv() {
                state.apply(u);
            }
        };
        drain(&mut state);
        let tid = ThreadId::new("t-relay");
        let _ = state.select(&tid, Utc::now());
        state.set_draft("go");
        backend.execute(state.submit_composer(Utc::now()).unwrap());
        drain(&mut state);
        backend.execute(state.stop().unwrap());
        rt.block_on(async { tokio::time::sleep(Duration::from_secs(30)).await });
        drain(&mut state);
        assert_eq!(state.thread_status(&tid), Some(ThreadStatus::Idle));
        assert!(matches!(
            state.transcript(&tid).items().last().unwrap().kind,
            ItemKind::Error { .. }
        ));
    }
}

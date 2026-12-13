//! Which thread folder can open in which editor, and what activating the control should do.

use std::collections::{BTreeSet, HashMap};

use kiln_protocol::editor::{
    EDITORS, EditorId, LaunchEditorInput, RemoteOpenTarget, build_remote_open_url,
};

use super::{AppState, Command, EnvironmentId, EnvironmentKind, ThreadId, WorkspaceRoot};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EditorConfig {
    pub installed: Vec<EditorId>,
    pub targets: Vec<RemoteOpenTarget>,
}

#[derive(Default)]
pub(crate) struct EditorState {
    pub configs: HashMap<EnvironmentId, EditorConfig>,
    pub last_editor: Option<EditorId>,
    pub opened_over_ssh: BTreeSet<String>,
}

pub enum EditorUnavailable {
    NoEditors,
    NoRoute(String),
}

impl EditorUnavailable {
    pub fn message(&self) -> String {
        match self {
            Self::NoEditors => "No installed editors found".into(),
            Self::NoRoute(machine) => format!("No SSH route to {machine}"),
        }
    }
}

pub enum EditorControl {
    Hidden,
    Unavailable(EditorUnavailable),
    Ready {
        editors: Vec<EditorId>,
        preferred: EditorId,
        ssh_hint: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditorEffect {
    Local(LaunchEditorInput),
    Remote {
        environment_id: EnvironmentId,
        editor: EditorId,
        url: String,
    },
}

enum Destination<'a> {
    Local,
    Ssh(&'a RemoteOpenTarget),
}

struct EditorChoice<'a> {
    root: WorkspaceRoot,
    destination: Destination<'a>,
    machine: &'a str,
    editors: Vec<EditorId>,
    preferred: EditorId,
}

impl AppState {
    fn editor_ready(
        &self,
        thread: &ThreadId,
    ) -> Result<Option<EditorChoice<'_>>, EditorUnavailable> {
        if self.is_drafting() {
            return Ok(None);
        }
        let Some(root) = self.file_root_of(thread) else {
            return Ok(None);
        };
        let Some(environment) = self
            .environments()
            .iter()
            .find(|env| env.id == root.environment_id)
        else {
            return Ok(None);
        };

        let destination = if environment.kind == EnvironmentKind::Local {
            Destination::Local
        } else {
            let target = self
                .editor
                .configs
                .get(&environment.id)
                .and_then(|config| config.targets.first())
                .ok_or_else(|| EditorUnavailable::NoRoute(environment.label.clone()))?;
            Destination::Ssh(target)
        };

        let local = self
            .environments()
            .iter()
            .find(|env| env.kind == EnvironmentKind::Local)
            .and_then(|env| self.editor.configs.get(&env.id));
        let mut editors: Vec<_> = EDITORS
            .iter()
            .filter(|editor| local.is_some_and(|local| local.installed.contains(&editor.id)))
            .map(|editor| editor.id)
            .collect();
        if editors.is_empty() && matches!(destination, Destination::Ssh(_)) {
            editors.push(EditorId::VsCode);
        }
        let first = *editors.first().ok_or(EditorUnavailable::NoEditors)?;
        let preferred = self
            .editor
            .last_editor
            .filter(|editor| editors.contains(editor))
            .unwrap_or(first);
        Ok(Some(EditorChoice {
            root,
            destination,
            machine: &environment.label,
            editors,
            preferred,
        }))
    }

    pub fn editor_control(&self, thread: &ThreadId) -> EditorControl {
        match self.editor_ready(thread) {
            Ok(Some(ready)) => {
                let ssh_hint = (matches!(ready.destination, Destination::Ssh(_))
                    && !self
                        .editor
                        .opened_over_ssh
                        .contains(ready.root.environment_id.as_str()))
                .then(|| format!("Opens over SSH. Needs your key on {}", ready.machine));
                EditorControl::Ready {
                    editors: ready.editors,
                    preferred: ready.preferred,
                    ssh_hint,
                }
            }
            Ok(None) => EditorControl::Hidden,
            Err(reason) => EditorControl::Unavailable(reason),
        }
    }

    pub fn open_editor(&self, thread: &ThreadId) -> Option<Command> {
        let ready = self.editor_ready(thread).ok()??;
        let editor = ready.preferred;
        Some(Command::OpenEditor(match ready.destination {
            Destination::Local => EditorEffect::Local(LaunchEditorInput {
                cwd: ready.root.cwd,
                editor,
                position: None,
                project_root: None,
                reveal: None,
            }),
            Destination::Ssh(target) => EditorEffect::Remote {
                environment_id: ready.root.environment_id,
                editor,
                url: build_remote_open_url(editor, target, &ready.root.cwd)?,
            },
        }))
    }

    pub fn choose_editor(&mut self, thread: &ThreadId, editor: EditorId) -> bool {
        if self.editor.last_editor == Some(editor)
            || !self
                .editor_ready(thread)
                .is_ok_and(|ready| ready.is_some_and(|ready| ready.editors.contains(&editor)))
        {
            return false;
        }
        self.editor.last_editor = Some(editor);
        true
    }

    pub fn last_editor(&self) -> Option<EditorId> {
        self.editor.last_editor
    }
}

//! The skills an instance offers in one folder (`ServerProvider.workspaceSnapshots`), read when a
//! client asks for that folder (T3's `refreshWorkspaceSnapshot`). What the instance's own probe
//! found stands for every folder nobody asked about.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use kiln_providers::models::ProviderSkill;
use serde_json::{Value, json};

use super::ProviderRegistry;

/// `PROVIDER_WORKSPACE_SNAPSHOT_TTL_MS`: how long an answer stands before a client's next ask
/// reads the folder again.
const TTL: Duration = Duration::from_secs(5 * 60);
/// `MAX_WORKSPACE_SNAPSHOTS_PER_PROVIDER`.
const MAX_FOLDERS: usize = 16;

struct Folder {
    cwd: String,
    read_at: Instant,
    checked_at: String,
    skills: Vec<ProviderSkill>,
}

/// Each instance's folders, the least recently read first.
#[derive(Default)]
pub(super) struct WorkspaceSkills(RwLock<HashMap<String, Vec<Folder>>>);

impl WorkspaceSkills {
    pub(super) fn forget(&self, instance_id: &str) {
        self.0.write().unwrap().remove(instance_id);
    }

    /// Drops what the other instances offered in `cwd`.
    fn forget_elsewhere(&self, instance_id: &str, cwd: &str) {
        for (other, folders) in self.0.write().unwrap().iter_mut() {
            if other != instance_id {
                folders.retain(|folder| folder.cwd != cwd);
            }
        }
    }

    fn is_current(&self, instance_id: &str, cwd: &str) -> bool {
        let folders = self.0.read().unwrap();
        let mut known = folders.get(instance_id).into_iter().flatten();
        known.any(|folder| folder.cwd == cwd && folder.read_at.elapsed() < TTL)
    }

    /// A slow answer does not replace the one to a later question.
    fn insert(&self, instance_id: &str, folder: Folder) {
        let mut folders = self.0.write().unwrap();
        let known = folders.entry(instance_id.to_owned()).or_default();
        let mut others = known.iter().filter(|other| other.cwd == folder.cwd);
        if others.any(|other| other.read_at > folder.read_at) {
            return;
        }
        known.retain(|other| other.cwd != folder.cwd);
        known.push(folder);
        let excess = known.len().saturating_sub(MAX_FOLDERS);
        known.drain(..excess);
    }

    /// `workspaceSnapshots`, with the instance's own slash commands. `None` when no folder was
    /// asked about.
    pub(super) fn snapshots(&self, instance_id: &str, slash_commands: &Value) -> Option<Value> {
        let folders = self.0.read().unwrap();
        let known = folders.get(instance_id).filter(|known| !known.is_empty())?;
        let snapshots = known.iter().map(|folder| {
            json!({
                "cwd": folder.cwd,
                "checkedAt": folder.checked_at,
                "slashCommands": slash_commands,
                "skills": folder.skills,
            })
        });
        Some(snapshots.collect())
    }
}

impl ProviderRegistry {
    /// Reads the skills the instance offers in `cwd`, unless they were read a moment ago and the
    /// client does not ask for them `fresh`, which also drops the other instances' for `cwd`. When that fails, what was known stays. `false`: this
    /// instance cannot tell a folder's skills apart.
    pub async fn refresh_workspace_skills(
        &self,
        instance_id: &str,
        cwd: &str,
        fresh: bool,
    ) -> bool {
        let Ok(spec) = self.usable(instance_id) else {
            return false;
        };
        if !fresh && self.workspace_skills.is_current(instance_id, cwd) {
            return true;
        }
        if fresh {
            self.workspace_skills.forget_elsewhere(instance_id, cwd);
            self.notify_providers_changed();
        }
        let read_at = Instant::now();
        let checked_at = super::maintenance::now();
        let skills = match spec.instance.workspace_skills(PathBuf::from(cwd)).await {
            Ok(Some(skills)) => skills,
            Ok(None) => return false,
            Err(error) => {
                tracing::warn!(instance = instance_id, cwd, %error, "reading skills failed");
                return true;
            }
        };
        {
            // Held while storing, so an instance replaced meanwhile does not get these.
            let entries = self.entries.read().unwrap();
            if !super::is_current(&entries, &spec) {
                return true;
            }
            let folder = Folder {
                cwd: cwd.to_owned(),
                read_at,
                checked_at,
                skills,
            };
            self.workspace_skills.insert(instance_id, folder);
        }
        self.notify_providers_changed();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(cwd: &str, read_at: Instant, checked_at: &str) -> Folder {
        Folder {
            cwd: cwd.into(),
            read_at,
            checked_at: checked_at.into(),
            skills: Vec::new(),
        }
    }

    #[test]
    fn a_slow_answer_does_not_replace_a_later_one() {
        let known = WorkspaceSkills::default();
        let asked = Instant::now();
        let later = asked + Duration::from_secs(1);
        known.insert("codex", folder("/a", later, "later"));
        known.insert("codex", folder("/a", asked, "slow"));
        let shown = known.snapshots("codex", &json!([])).unwrap();
        assert_eq!(shown.as_array().unwrap().len(), 1);
        assert_eq!(shown[0]["checkedAt"], "later");
    }

    #[test]
    fn only_the_folders_read_last_are_kept() {
        let known = WorkspaceSkills::default();
        for n in 0..20 {
            known.insert("codex", folder(&format!("/{n}"), Instant::now(), ""));
        }
        let shown = known.snapshots("codex", &json!([])).unwrap();
        assert_eq!(shown.as_array().unwrap().len(), 16);
        assert_eq!(shown[0]["cwd"], "/4");
    }
}

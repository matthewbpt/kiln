//! Folders the server manages for projects: the "No project" scratch project (a folder per
//! thread), new named projects scaffolded as git repositories, and turning a scratch thread's
//! folder into a project. Mirrors `ManagedProjectFolders.ts` and `ScratchThreadPromotion.ts`;
//! the folder layout and file contents were checked against a real T3 server.

use std::path::{Path, PathBuf};

use kiln_protocol::ids::{ProjectId, ThreadId};
use serde_json::json;

use super::Orchestrator;

/// What `projects.createNew` answers with.
#[derive(Debug, Clone, PartialEq)]
pub struct NamedProject {
    pub project_id: ProjectId,
    pub workspace_root: PathBuf,
    pub commit_error: Option<String>,
}

const ICON_BACKGROUNDS: [&str; 15] = [
    "#dc2626", "#ea580c", "#d97706", "#16a34a", "#059669", "#0d9488", "#0891b2", "#0284c7",
    "#2563eb", "#4f46e5", "#7c3aed", "#9333ea", "#c026d3", "#db2777", "#e11d48",
];
const MAX_NAMED_FOLDER_ATTEMPTS: usize = 100;
const SCRATCH_TITLE: &str = "No project";

/// Latin letters with diacritics folded to ASCII (`foldLatinDiacritics`).
fn fold_latin(text: &str) -> String {
    const FOLDS: &[(&str, &str)] = &[
        ("ÀÁÂÃÄÅĀĂĄ", "A"),
        ("àáâãäåāăą", "a"),
        ("ÇĆČ", "C"),
        ("çćč", "c"),
        ("ĎĐÐ", "D"),
        ("ďđð", "d"),
        ("ÈÉÊËĒĘĚ", "E"),
        ("èéêëēęě", "e"),
        ("Ğ", "G"),
        ("ğ", "g"),
        ("ÌÍÎÏĪİ", "I"),
        ("ìíîïīı", "i"),
        ("ŁĽ", "L"),
        ("łľ", "l"),
        ("ÑŃŇ", "N"),
        ("ñńň", "n"),
        ("ÒÓÔÕÖØŌŐ", "O"),
        ("òóôõöøōő", "o"),
        ("ŔŘ", "R"),
        ("ŕř", "r"),
        ("ŚŞŠ", "S"),
        ("śşš", "s"),
        ("ŤŢ", "T"),
        ("ťţ", "t"),
        ("ÙÚÛÜŪŮŰŲ", "U"),
        ("ùúûüūůűų", "u"),
        ("ÝŸ", "Y"),
        ("ýÿ", "y"),
        ("ŹŻŽ", "Z"),
        ("źżž", "z"),
        ("ß", "ss"),
        ("Æ", "AE"),
        ("æ", "ae"),
        ("Œ", "OE"),
        ("œ", "oe"),
        ("Þ", "TH"),
        ("þ", "th"),
    ];
    text.chars()
        .map(|c| {
            FOLDS
                .iter()
                .find(|(from, _)| from.contains(c))
                .map_or_else(|| c.to_string(), |(_, to)| (*to).to_owned())
        })
        .collect()
}

/// A folder name for a new project (`newProjectFolderName`).
pub(crate) fn new_project_folder_name(name: &str) -> String {
    let lowered = fold_latin(name).to_lowercase();
    let mut slug = String::new();
    for c in lowered.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug: String = slug.trim_start_matches('-').chars().take(64).collect();
    let slug = slug.trim_end_matches('-').to_owned();
    if slug.is_empty() {
        return "project".into();
    }
    const RESERVED: &[&str] = &[
        "con", "prn", "aux", "nul", "com1", "com2", "com3", "com4", "com5", "com6", "com7", "com8",
        "com9", "lpt1", "lpt2", "lpt3", "lpt4", "lpt5", "lpt6", "lpt7", "lpt8", "lpt9",
    ];
    if RESERVED.contains(&slug.as_str()) {
        format!("{slug}-project")
    } else {
        slug
    }
}

fn folder_words(text: &str) -> String {
    let folded = fold_latin(text).to_lowercase();
    let words: Vec<&str> = folded
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(5)
        .collect();
    let joined: String = words.join("-").chars().take(48).collect();
    joined.trim_end_matches('-').to_owned()
}

fn icon_svg(name: &str) -> String {
    let words: Vec<&str> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    let mut initials: String = words
        .iter()
        .take(2)
        .filter_map(|w| w.chars().next())
        .collect::<String>()
        .to_uppercase();
    if initials.is_empty() {
        initials = name
            .trim()
            .chars()
            .next()
            .map_or("?".into(), |c| c.to_string());
    }
    // The string hash JavaScript computes over UTF-16 code units, as a u32.
    let hash = name.encode_utf16().fold(0u32, |hash, unit| {
        hash.wrapping_mul(31).wrapping_add(u32::from(unit))
    });
    let background = ICON_BACKGROUNDS[hash as usize % ICON_BACKGROUNDS.len()];
    let size = if initials.chars().count() > 1 { 26 } else { 32 };
    let initials = initials
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 64 64\">\n  <rect width=\"64\" height=\"64\" rx=\"14\" fill=\"{background}\"/>\n  <text x=\"32\" y=\"32\" dy=\"0.35em\" text-anchor=\"middle\" font-family=\"ui-sans-serif, system-ui, -apple-system, sans-serif\" font-size=\"{size}\" font-weight=\"600\" fill=\"#ffffff\">{initials}</text>\n</svg>\n"
    )
}

fn readme(name: &str) -> String {
    format!(
        "<img src=\"assets/icon.svg\" width=\"64\" height=\"64\" alt=\"\">\n\n# {name}\n\nCreated in Kiln.\n"
    )
}

fn describe_commit_failure(stderr: &str) -> String {
    let lowered = stderr.to_lowercase();
    if lowered.contains("identity unknown")
        || lowered.contains("tell me who you are")
        || lowered.contains("no name was given")
        || lowered.contains("no email was given")
    {
        return "Git has no name or email on this machine. Set user.name and user.email, then commit."
            .into();
    }
    stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .unwrap_or("Git could not make the first commit.")
        .to_owned()
}

impl Orchestrator {
    pub fn scratch_root(&self) -> PathBuf {
        self.inner.home.join("scratch")
    }

    pub fn new_projects_root(&self) -> PathBuf {
        self.inner.home.join("projects")
    }

    /// Scratch folders inside a work tree would inherit its status and checkpoints.
    async fn scratch_unavailable(&self) -> Option<String> {
        let home = self.inner.home.clone();
        let root = kiln_git::repo::repository_root(&home).await?;
        Some(format!(
            "Threads without a project are off because the Kiln home {} is inside the Git repository {}. If that repository was created by mistake, move {}/.git out of the way; otherwise point KILN_HOME (or --home) at a folder outside it. Then restart Kiln.",
            home.display(),
            root.display(),
            root.display()
        ))
    }

    /// The scratch folder, or `None` when this home cannot have one.
    pub async fn scratch_workspace_root(&self) -> Option<PathBuf> {
        let available = match self.inner.scratch_available.get() {
            Some(known) => *known,
            None => {
                let probed = self.scratch_unavailable().await.is_none();
                let _ = self.inner.scratch_available.set(probed);
                probed
            }
        };
        available.then(|| self.scratch_root())
    }

    /// The scratch folder as last probed (for configs built without awaiting).
    pub fn known_scratch_root(&self) -> Option<PathBuf> {
        self.inner
            .scratch_available
            .get()
            .copied()
            .unwrap_or(false)
            .then(|| self.scratch_root())
    }

    /// The project that owns the scratch folder, creating it on first use.
    pub async fn ensure_scratch_project(&self) -> Result<ProjectId, String> {
        if let Some(reason) = self.scratch_unavailable().await {
            return Err(reason);
        }
        let root = self.scratch_root();
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|_| "Failed to create the folder for threads without a project.".to_owned())?;
        let workspace = self.scratch_project_root(&root).await;
        let id = uuid::Uuid::new_v4().to_string();
        let (project, created) = self
            .bootstrap_project(
                &format!("scratch-project:{id}"),
                &id,
                SCRATCH_TITLE,
                &workspace.display().to_string(),
            )
            .await
            .map_err(|_| {
                "Failed to create the project for threads without a project.".to_owned()
            })?;
        if created {
            // Set once at create, so a user's own icon choice is never overwritten.
            self.mutate_project(json!({
                "type": "project.update", "commandId": format!("scratch-project-icon:{id}"),
                "projectId": project.id,
                "projectIcon": {"kind": "lucide", "name": "message-square-dashed", "color": "gray"},
            }))
            .await
            .map_err(|_| {
                "Failed to create the project for threads without a project.".to_owned()
            })?;
        }
        Ok(project.id)
    }

    /// A symlinked scratch folder may have its project at the link or at its target.
    async fn scratch_project_root(&self, root: &Path) -> PathBuf {
        let Ok(target) = tokio::fs::canonicalize(root).await else {
            return root.to_path_buf();
        };
        if target == root {
            return target;
        }
        let wanted = target.display().to_string();
        let owned = self
            .blocking(|store| store.projects())
            .await
            .map(|projects| projects.iter().any(|p| p.workspace_root == wanted))
            .unwrap_or(false);
        if owned { target } else { root.to_path_buf() }
    }

    pub async fn is_scratch_project(&self, project_id: &ProjectId) -> bool {
        let Some(root) = self.scratch_workspace_root().await else {
            return false;
        };
        let scratch_project_root = self.scratch_project_root(&root).await;
        let id = project_id.clone();
        self.blocking(move |store| store.project(&id))
            .await
            .ok()
            .flatten()
            .is_some_and(|p| Path::new(&p.workspace_root) == scratch_project_root)
    }

    /// The folder a scratch thread works in, claimed for it; `None` for any other project.
    pub(crate) async fn folder_for_thread(
        &self,
        project_id: &ProjectId,
        thread_id: &ThreadId,
        text: &str,
    ) -> Result<Option<PathBuf>, String> {
        let failed = || "Failed to create the folder for threads without a project.".to_owned();
        if !self.is_scratch_project(project_id).await {
            return Ok(None);
        }
        let root = self.scratch_project_root(&self.scratch_root()).await;
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|_| failed())?;
        let date = self.now().to_string().chars().take(10).collect::<String>();
        let words = folder_words(text);
        let id: String = thread_id
            .as_str()
            .to_lowercase()
            .chars()
            .filter(char::is_ascii_alphanumeric)
            .collect();
        let name = |part: &str| {
            let parts: Vec<&str> = [date.as_str(), words.as_str(), part]
                .into_iter()
                .filter(|p| !p.is_empty())
                .collect();
            root.join(parts.join("-"))
        };
        let short: String = id
            .chars()
            .rev()
            .take(8)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let full = name(&id);
        let candidates = [
            name(&short),
            full.clone(),
            PathBuf::from(format!(
                "{}-{}",
                full.display(),
                &uuid::Uuid::new_v4().to_string()[..8]
            )),
        ];
        for folder in candidates {
            // A non-recursive mkdir atomically claims the name.
            match tokio::fs::create_dir(&folder).await {
                Ok(()) => return Ok(Some(folder)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err(failed()),
            }
        }
        Err(failed())
    }

    /// A new project in its own folder under the new-projects root, scaffolded as a repository.
    pub async fn create_named_project(&self, name: &str) -> Result<NamedProject, String> {
        let git_action = self.inner.work_gate.git_action();
        let _git_action = git_action.ok_or(crate::work::CLOSED)?;
        let folder_failed = "Failed to create the project folder.".to_owned();
        let root = self.new_projects_root();
        tokio::fs::create_dir_all(&root)
            .await
            .map_err(|_| folder_failed.clone())?;
        let base = new_project_folder_name(name);
        let mut claimed = None;
        for attempt in 1..=MAX_NAMED_FOLDER_ATTEMPTS {
            let leaf = if attempt == 1 {
                base.clone()
            } else {
                format!("{base}-{attempt}")
            };
            match tokio::fs::create_dir(root.join(&leaf)).await {
                Ok(()) => {
                    claimed = Some(root.join(leaf));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err(folder_failed),
            }
        }
        let Some(folder) = claimed else {
            return Err(folder_failed);
        };
        let commit_error = match self.scaffold_repository(&folder, name).await {
            Ok(commit_error) => commit_error,
            Err(message) => {
                let _ = tokio::fs::remove_dir_all(&folder).await;
                return Err(message);
            }
        };
        let id = uuid::Uuid::new_v4().to_string();
        let created = self
            .mutate_project(json!({
                "type": "project.create", "commandId": format!("named-project:{id}"),
                "projectId": id, "title": name, "workspaceRoot": folder.display().to_string(),
            }))
            .await;
        if created.is_err() {
            // Only remove a folder no project owns.
            let owned = folder.display().to_string();
            let owner = self
                .blocking(|store| store.projects())
                .await
                .map(|ps| ps.iter().any(|p| p.workspace_root == owned))
                .unwrap_or(true);
            if !owner {
                let _ = tokio::fs::remove_dir_all(&folder).await;
            }
            return Err("Failed to create the project.".into());
        }
        Ok(NamedProject {
            project_id: ProjectId::new(id),
            workspace_root: folder,
            commit_error,
        })
    }

    /// `git init`, a README and an icon, committed. `Ok(Some(reason))` when only the commit failed.
    async fn scaffold_repository(&self, cwd: &Path, name: &str) -> Result<Option<String>, String> {
        let failed = |_: &dyn std::fmt::Display| "Failed to create the project folder.".to_owned();
        let git_missing =
            || "Git isn't installed on this machine. Install Git to create a project.".to_owned();
        let run =
            |args: &'static [&'static str]| async move { kiln_git::repo::run_git(cwd, args).await };
        let configured = kiln_git::repo::run_git(cwd, &["config", "--get", "init.defaultBranch"])
            .await
            .map_err(|e| match e {
                kiln_git::GitError::Spawn(_) => git_missing(),
                other => failed(&other),
            })?;
        let branch = Some(configured.stdout.trim().to_owned())
            .filter(|b| configured.code == Some(0) && !b.is_empty())
            .unwrap_or_else(|| "main".into());
        let init = kiln_git::repo::run_git(cwd, &["init", &format!("--initial-branch={branch}")])
            .await
            .map_err(|e| match e {
                kiln_git::GitError::Spawn(_) => git_missing(),
                other => failed(&other),
            })?;
        if init.code != Some(0) {
            return Err(failed(&init.stderr));
        }
        tokio::fs::write(cwd.join("README.md"), readme(name))
            .await
            .map_err(|e| failed(&e))?;
        tokio::fs::create_dir(cwd.join("assets"))
            .await
            .map_err(|e| failed(&e))?;
        tokio::fs::write(cwd.join("assets/icon.svg"), icon_svg(name))
            .await
            .map_err(|e| failed(&e))?;
        let add = run(&[
            "-c",
            "core.safecrlf=false",
            "add",
            "--force",
            "--",
            "README.md",
            "assets/icon.svg",
        ])
        .await
        .map_err(|e| failed(&e))?;
        if add.code != Some(0) {
            return Err(failed(&add.stderr));
        }
        let commit = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            run(&["commit", "--message", "Initial commit"]),
        )
        .await;
        Ok(match commit {
            Ok(Ok(output)) if output.code == Some(0) => None,
            Ok(Ok(output)) => Some(describe_commit_failure(&output.stderr)),
            Ok(Err(error)) => Some(format!(
                "Git command failed in ManagedProjectFolders.commit ({}): {error}",
                cwd.display(),
            )),
            Err(_) => Some(format!(
                "Git command failed in ManagedProjectFolders.commit ({}): Git command timed out.",
                cwd.display(),
            )),
        })
    }

    /// Turns a scratch thread's own folder into a project and moves the threads working there
    /// into it. Running it again finishes a partial move.
    pub async fn promote_scratch_thread(&self, thread_id: &ThreadId) -> Result<ProjectId, String> {
        let projection = self
            .projection(thread_id)
            .await
            .map_err(|_| "Could not read the thread.".to_owned())?
            .ok_or("Thread not found.")?;
        let thread = &projection.thread;
        let project_id = thread.project_id.clone();
        let id = project_id.clone();
        let project = self
            .blocking(move |store| store.project(&id))
            .await
            .map_err(|_| "Could not read the thread's project.".to_owned())?;
        let folder = thread
            .worktree_path
            .clone()
            .or_else(|| project.as_ref().map(|p| p.workspace_root.clone()));
        let is_scratch = self.is_scratch_project(&project_id).await;
        let already_promoted = project
            .as_ref()
            .is_some_and(|p| Some(&p.workspace_root) == folder.as_ref())
            && !is_scratch;
        let refusal = "Only a No project thread with its own folder can become a project.";
        let (Some(folder), Some(scratch)) = (folder, self.scratch_workspace_root().await) else {
            return Err(refusal.into());
        };
        let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let parent_is_scratch = Path::new(&folder)
            .parent()
            .is_some_and(|parent| real(parent) == real(&scratch));
        if !parent_is_scratch || !(is_scratch || already_promoted) {
            return Err(refusal.into());
        }

        let snapshot = self
            .blocking(|store| store.shell_snapshot())
            .await
            .map_err(|_| "Could not read the threads in this folder.".to_owned())?;
        let mut moving = Vec::new();
        for candidate in snapshot
            .threads
            .iter()
            .chain(snapshot.archived_threads.iter())
        {
            let here = candidate.worktree_path.as_deref() == Some(folder.as_str());
            let is_this = candidate.id == *thread_id && is_scratch;
            if (here && self.is_scratch_project(&candidate.project_id).await) || is_this {
                if !moving
                    .iter()
                    .any(|(id, _): &(ThreadId, String)| *id == candidate.id)
                {
                    moving.push((candidate.id.clone(), candidate.title.clone()));
                }
                if candidate.active_run_id.is_some() {
                    return Err(format!(
                        "\"{}\" is still working. Finish or stop it first.",
                        candidate.title
                    ));
                }
            }
        }

        let new_id = uuid::Uuid::new_v4().to_string();
        let (target, _) = self
            .bootstrap_project(
                &format!("scratch-promotion-project:{new_id}"),
                &new_id,
                &thread.title,
                &folder,
            )
            .await
            .map_err(|_| "Could not create the project.".to_owned())?;
        for (moved, title) in moving {
            let adopt: kiln_protocol::orchestration::Command = serde_json::from_value(json!({
                "type": "thread.project.adopt-folder",
                "commandId": format!("scratch-promotion:{}", uuid::Uuid::new_v4()),
                "threadId": moved, "projectId": target.id,
            }))
            .map_err(|e| e.to_string())?;
            self.dispatch(adopt)
                .await
                .map_err(|_| format!("Could not move \"{title}\". Try again."))?;
        }
        Ok(target.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_folder_names_are_slugs() {
        assert_eq!(
            new_project_folder_name("My Cool Project"),
            "my-cool-project"
        );
        assert_eq!(new_project_folder_name("  Crème brûlée! "), "creme-brulee");
        assert_eq!(new_project_folder_name("???"), "project");
        assert_eq!(new_project_folder_name("con"), "con-project");
        assert_eq!(new_project_folder_name(&"a".repeat(80)).len(), 64);
    }

    #[test]
    fn scratch_folder_words_are_the_first_five() {
        assert_eq!(
            folder_words("Fix the login bug in the app now"),
            "fix-the-login-bug-in"
        );
        assert_eq!(folder_words("  !!  "), "");
    }

    #[test]
    fn icons_hash_like_javascript() {
        // A real T3 server picked #ea580c and "MC" for this name.
        let svg = icon_svg("My Cool Project");
        assert!(svg.contains("fill=\"#ea580c\""), "{svg}");
        assert!(svg.contains(">MC</text>"));
    }
}

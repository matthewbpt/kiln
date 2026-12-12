//! Where a session's folder belongs here (spec: `docs/specs/IMP2-cli-session-import.md`,
//! "Projects" and "Never listed").
//!
//! In order: the deepest existing project that contains the folder; else the main checkout of the
//! git repository it is in; else the folder itself. A linked worktree maps by its main checkout
//! and becomes the thread's `worktreePath`.

use std::path::{Path, PathBuf};

/// Where a session lands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Placement {
    pub project_root: String,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
}

/// The temp folders of this system.
pub fn system_temp_folders() -> Vec<PathBuf> {
    let mut temp = vec![
        std::env::temp_dir(),
        PathBuf::from("/tmp"),
        PathBuf::from("/private/tmp"),
        PathBuf::from("/var/folders"),
        PathBuf::from("/private/var/folders"),
    ];
    temp.retain(|p| p != Path::new("/"));
    temp
}

/// The folders no session is imported from: the home folder, temp folders, `~/Downloads`,
/// `~/Documents/Codex`, T3's own folders and Kiln's.
pub struct Exclusions {
    pub home: PathBuf,
    pub temp: Vec<PathBuf>,
    pub own: Vec<PathBuf>,
}

impl Exclusions {
    /// `temp` are the system's temp folders (see [`system_temp_folders`]).
    pub fn new(home: &Path, kiln_home: &Path, temp: Vec<PathBuf>) -> Self {
        Self {
            home: home.to_path_buf(),
            temp,
            own: vec![
                home.join("Downloads"),
                home.join("Documents").join("Codex"),
                home.join(".t3"),
                home.join(".kiln"),
                kiln_home.to_path_buf(),
            ],
        }
    }

    pub fn excludes(&self, folder: &Path) -> bool {
        // A session in the home folder itself is not a project; one in a folder under it is.
        folder == self.home
            || self.temp.iter().any(|t| folder.starts_with(t))
            || self.own.iter().any(|o| folder.starts_with(o))
            || !folder.is_dir()
    }
}

/// `path` has `root` as a whole-segment prefix.
fn within(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
}

struct Checkout {
    /// The folder holding the `.git` entry.
    root: PathBuf,
    /// For a linked worktree: its main checkout and branch.
    main: Option<(PathBuf, Option<String>)>,
}

/// The git checkout that holds `folder`, found by walking up to a `.git` entry.
fn checkout_of(folder: &Path) -> Option<Checkout> {
    for dir in folder.ancestors() {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some(Checkout {
                root: dir.to_path_buf(),
                main: None,
            });
        }
        if dot_git.is_file() {
            // `gitdir: <main>/.git/worktrees/<name>`
            let text = std::fs::read_to_string(&dot_git).ok()?;
            let gitdir = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
            let gitdir = if gitdir.is_absolute() {
                gitdir
            } else {
                dir.join(gitdir)
            };
            let main = gitdir
                .ancestors()
                .find(|a| a.file_name().is_some_and(|n| n == ".git"))
                .and_then(Path::parent)
                .map(Path::to_path_buf);
            let branch = std::fs::read_to_string(gitdir.join("HEAD"))
                .ok()
                .and_then(|head| {
                    head.trim()
                        .strip_prefix("ref: refs/heads/")
                        .map(str::to_owned)
                });
            return Some(Checkout {
                root: dir.to_path_buf(),
                main: main.map(|m| (m, branch)),
            });
        }
    }
    None
}

/// Where `folder` belongs, given the roots of the projects that exist here.
pub fn place(folder: &Path, projects: &[PathBuf]) -> Placement {
    let deepest = |lookup: &Path| {
        projects
            .iter()
            .filter(|root| within(lookup, root))
            .max_by_key(|root| root.components().count())
            .cloned()
    };
    let text = |p: &Path| p.to_string_lossy().into_owned();
    let Some(checkout) = checkout_of(folder) else {
        return Placement {
            project_root: text(&deepest(folder).unwrap_or_else(|| folder.to_path_buf())),
            worktree_path: None,
            branch: None,
        };
    };
    match checkout.main {
        // A linked worktree maps by its main checkout, at the same place inside it.
        Some((main, branch)) if main.is_dir() => {
            let inside = folder.strip_prefix(&checkout.root).unwrap_or(Path::new(""));
            let project = deepest(&main.join(inside)).unwrap_or(main);
            Placement {
                project_root: text(&project),
                worktree_path: Some(text(&checkout.root)),
                branch,
            }
        }
        _ => Placement {
            project_root: text(&deepest(folder).unwrap_or(checkout.root)),
            worktree_path: None,
            branch: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(dir: &Path) {
        std::fs::create_dir_all(dir.join(".git")).unwrap();
    }

    fn linked_worktree(main: &Path, at: &Path, branch: &str) {
        let gitdir = main.join(".git/worktrees").join(at.file_name().unwrap());
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::write(gitdir.join("HEAD"), format!("ref: refs/heads/{branch}\n")).unwrap();
        std::fs::create_dir_all(at).unwrap();
        std::fs::write(at.join(".git"), format!("gitdir: {}\n", gitdir.display())).unwrap();
    }

    #[test]
    fn a_folder_goes_to_the_deepest_project_that_contains_it() {
        let dir = tempfile::tempdir().unwrap();
        let (outer, inner) = (dir.path().join("mono"), dir.path().join("mono/pkg"));
        std::fs::create_dir_all(&inner).unwrap();
        repo(&outer);
        let placed = place(&inner.join("src"), &[outer.clone(), inner.clone()]);
        assert_eq!(placed.project_root, inner.to_string_lossy());
        assert_eq!(placed.worktree_path, None);
    }

    #[test]
    fn with_no_project_a_repository_subfolder_goes_to_the_repository() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("app");
        std::fs::create_dir_all(root.join("crates/x")).unwrap();
        repo(&root);
        let placed = place(&root.join("crates/x"), &[]);
        assert_eq!(placed.project_root, root.to_string_lossy());
    }

    #[test]
    fn outside_any_repository_the_folder_is_its_own_project() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        assert_eq!(place(&folder, &[]).project_root, folder.to_string_lossy());
    }

    #[test]
    fn a_linked_worktree_belongs_to_its_main_checkout_and_keeps_its_own_path() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("app");
        let tree = dir.path().join("wt/feature");
        repo(&main);
        linked_worktree(&main, &tree, "feature/login");
        std::fs::create_dir_all(tree.join("pkg")).unwrap();
        let placed = place(&tree, &[]);
        assert_eq!(placed.project_root, main.to_string_lossy());
        assert_eq!(
            placed.worktree_path.as_deref(),
            Some(&*tree.to_string_lossy())
        );
        assert_eq!(placed.branch.as_deref(), Some("feature/login"));
        // A project at the main checkout is matched without asking, from a subfolder too.
        let placed = place(&tree.join("pkg"), std::slice::from_ref(&main));
        assert_eq!(placed.project_root, main.to_string_lossy());
        assert_eq!(
            placed.worktree_path.as_deref(),
            Some(&*tree.to_string_lossy())
        );
    }

    #[test]
    fn home_temp_downloads_t3_kiln_and_missing_folders_are_never_listed() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let kiln = dir.path().join("kiln-home");
        for sub in [
            "Downloads/x",
            "Documents/Codex/chat",
            ".t3/worktrees/a",
            "work/app",
        ] {
            std::fs::create_dir_all(home.join(sub)).unwrap();
        }
        std::fs::create_dir_all(&kiln).unwrap();
        let mut rules = Exclusions::new(&home, &kiln, system_temp_folders());
        // These folders are under the system's temp folder, which is excluded in itself.
        assert!(rules.excludes(&home.join("work/app")));
        rules.temp.retain(|t| !home.starts_with(t));
        assert!(rules.excludes(&home));
        assert!(rules.excludes(&home.join("Downloads/x")));
        assert!(rules.excludes(&home.join("Documents/Codex/chat")));
        assert!(rules.excludes(&home.join(".t3/worktrees/a")));
        assert!(rules.excludes(&kiln));
        assert!(rules.excludes(&home.join("gone")));
        assert!(rules.excludes(&Path::new("/tmp").join("anything")));
        assert!(!rules.excludes(&home.join("work/app")));
    }
}

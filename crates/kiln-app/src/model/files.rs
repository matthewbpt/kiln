//! Browsing a thread's files: the lazily loaded project tree (right panel) and the files open as tabs
//! beside the chat (main view). Everything goes through the thread's own server (`projects.*`),
//! so a remote machine's files work like local ones; nothing here touches GPUI or the disk.
//!
//! * The tree belongs to a [`WorkspaceRoot`] (a thread's worktree, else its project's folder), so
//!   threads sharing a folder share what is expanded.
//! * Open tabs belong to the *thread*: a thread's files are its worktree's, and the chat they sit
//!   next to is that thread's. Switching threads brings back that thread's tabs and active tab.
//! * File contents are cached per file ([`FileDoc`]) and shared by every thread that has it open.
//!   They are read again whenever a tab is activated or a turn ends, since the agent keeps editing.

use std::collections::{HashMap, HashSet};

use super::{AppState, Command, EnvironmentId, ThreadId};

/// A folder on one machine whose files can be browsed.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WorkspaceRoot {
    pub environment_id: EnvironmentId,
    pub cwd: String,
}

impl WorkspaceRoot {
    /// The folder's own name (its last path segment).
    pub fn name(&self) -> &str {
        let trimmed = self.cwd.trim_end_matches(['/', '\\']);
        trimmed
            .rsplit(['/', '\\'])
            .next()
            .filter(|n| !n.is_empty())
            .unwrap_or(&self.cwd)
    }
}

/// A file of a workspace, by its path relative to the workspace's root.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileRef {
    pub root: WorkspaceRoot,
    pub path: String,
}

impl FileRef {
    pub fn new(root: &WorkspaceRoot, path: impl Into<String>) -> Self {
        Self {
            root: root.clone(),
            path: path.into(),
        }
    }

    pub fn name(&self) -> &str {
        name_of(&self.path)
    }

    /// The folder it is in (empty for a file at the top).
    pub fn parent(&self) -> &str {
        parent_of(&self.path)
    }
}

fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

// ---- the tree ---------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Directory,
    File,
}

/// One child of a folder, as `projects.listEntries` reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntry {
    /// Relative to the workspace root, `/`-separated.
    pub path: String,
    pub kind: EntryKind,
    /// Git ignores it (`node_modules`, build output): shown dimmed.
    pub ignored: bool,
}

impl FileEntry {
    pub fn name(&self) -> &str {
        name_of(&self.path)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DirState {
    Loading,
    Loaded(Vec<FileEntry>),
    Failed(String),
}

/// What a visible row of the tree shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RowKind {
    Directory {
        expanded: bool,
    },
    File,
    /// Under an open folder whose listing has not arrived.
    Loading,
    Empty,
    Failed(String),
}

/// One visible row of the tree, top to bottom.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreeRow {
    /// The entry's path; for a placeholder row, the folder it stands in.
    pub path: String,
    pub name: String,
    pub depth: usize,
    pub kind: RowKind,
    pub ignored: bool,
}

/// The loaded and expanded folders of one workspace. Folders are listed when first opened.
#[derive(Debug, Default)]
pub struct FileTree {
    dirs: HashMap<String, DirState>,
    expanded: HashSet<String>,
}

/// Folders first, then by name, ignoring case (`a.rs` before `B.rs`).
fn entry_order(a: &FileEntry, b: &FileEntry) -> std::cmp::Ordering {
    let rank = |e: &FileEntry| u8::from(e.kind == EntryKind::File);
    rank(a)
        .cmp(&rank(b))
        .then_with(|| a.name().to_lowercase().cmp(&b.name().to_lowercase()))
        .then_with(|| a.name().cmp(b.name()))
}

impl FileTree {
    /// Lists the top level if it has not been (or last failed). Returns the folders to list.
    pub fn open_root(&mut self) -> Vec<String> {
        self.load_if_needed("")
    }

    fn load_if_needed(&mut self, dir: &str) -> Vec<String> {
        match self.dirs.get(dir) {
            None | Some(DirState::Failed(_)) => {
                self.dirs.insert(dir.to_owned(), DirState::Loading);
                vec![dir.to_owned()]
            }
            Some(_) => Vec::new(),
        }
    }

    pub fn is_expanded(&self, dir: &str) -> bool {
        self.expanded.contains(dir)
    }

    /// Opens or closes a folder; the folders to list (an unlisted one being opened).
    pub fn toggle(&mut self, dir: &str) -> Vec<String> {
        if self.expanded.remove(dir) {
            return Vec::new();
        }
        self.expanded.insert(dir.to_owned());
        self.load_if_needed(dir)
    }

    /// Opens every folder above `path` so its row shows; the folders to list.
    pub fn reveal(&mut self, path: &str) -> Vec<String> {
        let mut load = self.load_if_needed("");
        let mut prefix = String::new();
        let segments: Vec<&str> = path.split('/').collect();
        for segment in &segments[..segments.len().saturating_sub(1)] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(segment);
            self.expanded.insert(prefix.clone());
            load.extend(self.load_if_needed(&prefix));
        }
        load
    }

    /// Reads the top level and every open folder again, keeping what shows until it arrives.
    pub fn refresh(&mut self) -> Vec<String> {
        let mut dirs: Vec<String> = self.expanded.iter().cloned().collect();
        dirs.push(String::new());
        dirs.sort();
        dirs.dedup();
        for dir in &dirs {
            self.dirs.entry(dir.clone()).or_insert(DirState::Loading);
        }
        dirs
    }

    /// A folder's listing arrived (or failed). Folders that are gone from it are forgotten.
    pub fn apply(&mut self, dir: &str, result: Result<Vec<FileEntry>, String>) {
        // A late answer for a folder its parent no longer lists would bring it back from the dead.
        if !dir.is_empty()
            && let Some(DirState::Loaded(siblings)) = self.dirs.get(parent_of(dir))
            && !siblings.iter().any(|e| e.path == dir)
        {
            return;
        }
        let mut entries = match result {
            Ok(entries) => entries,
            Err(message) => {
                self.dirs.insert(dir.to_owned(), DirState::Failed(message));
                return;
            }
        };
        // A listing may carry deeper paths; only the folder's own children belong in it.
        entries.retain(|e| parent_of(&e.path) == dir);
        entries.sort_by(entry_order);
        let kept: HashSet<&str> = entries
            .iter()
            .filter(|e| e.kind == EntryKind::Directory)
            .map(|e| e.path.as_str())
            .collect();
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let vanished = |key: &str| {
            if key.is_empty() || key == dir || !key.starts_with(&prefix) {
                return false;
            }
            let rest = &key[prefix.len()..];
            let first = rest.split('/').next().unwrap_or(rest);
            !kept.contains(format!("{prefix}{first}").as_str())
        };
        let gone: Vec<String> = self
            .dirs
            .keys()
            .chain(self.expanded.iter())
            .filter(|k| vanished(k))
            .cloned()
            .collect();
        for key in gone {
            self.dirs.remove(&key);
            self.expanded.remove(&key);
        }
        self.dirs.insert(dir.to_owned(), DirState::Loaded(entries));
    }

    /// The visible rows: the top level's entries, each open folder followed by its own.
    pub fn rows(&self) -> Vec<TreeRow> {
        let mut rows = Vec::new();
        self.push_dir("", 0, &mut rows);
        rows
    }

    fn push_dir(&self, dir: &str, depth: usize, rows: &mut Vec<TreeRow>) {
        let placeholder = |kind: RowKind| TreeRow {
            path: dir.to_owned(),
            name: String::new(),
            depth,
            kind,
            ignored: false,
        };
        match self.dirs.get(dir) {
            None | Some(DirState::Loading) => rows.push(placeholder(RowKind::Loading)),
            Some(DirState::Failed(message)) => {
                rows.push(placeholder(RowKind::Failed(message.clone())))
            }
            Some(DirState::Loaded(entries)) if entries.is_empty() => {
                rows.push(placeholder(RowKind::Empty))
            }
            Some(DirState::Loaded(entries)) => {
                for entry in entries {
                    let directory = entry.kind == EntryKind::Directory;
                    let expanded = directory && self.expanded.contains(&entry.path);
                    rows.push(TreeRow {
                        path: entry.path.clone(),
                        name: entry.name().to_owned(),
                        depth,
                        kind: if directory {
                            RowKind::Directory { expanded }
                        } else {
                            RowKind::File
                        },
                        ignored: entry.ignored,
                    });
                    if expanded {
                        self.push_dir(&entry.path, depth + 1, rows);
                    }
                }
            }
        }
    }
}

// ---- file contents ----------------------------------------------------------------------------

/// What `projects.readFile` handed back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileBody {
    Text {
        contents: String,
        /// The file's whole size; more than `contents` when the server cut it off.
        byte_length: u64,
        truncated: bool,
    },
    /// Not text. The size is known when the server could say.
    Binary { byte_length: Option<u64> },
    /// An image the viewer draws (see [`image_mime`]), as the server sent it.
    Image {
        bytes: std::sync::Arc<[u8]>,
        mime: &'static str,
    },
    /// An image larger than the viewer will take ([`IMAGE_MAX_BYTES`]).
    TooLarge { byte_length: u64 },
}

/// The largest image the viewer fetches. T3 has no limit of its own (the browser decodes
/// whatever it is sent); a native client holds the decoded pixels too, so this one caps the
/// memory a single tab can take.
pub const IMAGE_MAX_BYTES: u64 = 64 * 1024 * 1024;

/// The type of an image file the viewer draws, by its extension (any case), or `None` for any
/// other file. T3 serves more types (AVIF, HEIC, TIFF) than this native viewer can decode.
pub fn image_mime(path: &str) -> Option<&'static str> {
    let (_, extension) = name_of(path).rsplit_once('.')?;
    Some(match extension.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        _ => return None,
    })
}

/// A file's last known state.
#[derive(Debug, Default)]
pub struct FileDoc {
    pub body: Option<FileBody>,
    /// Why the last read failed (the file is gone, unreadable, …).
    pub error: Option<String>,
    /// A read is in flight. The previous body, if any, stays up meanwhile.
    pub loading: bool,
    /// How many reads are in flight (the file is read again while an older read is under way).
    pending: u32,
    /// Changes whenever the shown body or error does, so a view knows when to refill.
    pub revision: u64,
}

impl FileDoc {
    fn finish(&mut self, result: Result<FileBody, String>) {
        self.pending = self.pending.saturating_sub(1);
        self.loading = self.pending > 0;
        match result {
            Ok(body) => {
                if self.body.as_ref() != Some(&body) || self.error.is_some() {
                    self.revision += 1;
                }
                self.body = Some(body);
                self.error = None;
            }
            Err(message) => {
                self.revision += 1;
                self.body = None;
                self.error = Some(message);
            }
        }
    }
}

/// How a file is shown: markdown can show its rendering or its text.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewMode {
    #[default]
    Preview,
    Source,
}

pub fn is_markdown(path: &str) -> bool {
    let name = name_of(path).to_lowercase();
    matches!(
        name.rsplit_once('.').map(|(_, ext)| ext),
        Some("md" | "markdown" | "mdx")
    ) || name == "readme"
}

/// The language the editor highlights `path` as (a name the highlighter knows), if any.
pub fn language_of(path: &str) -> Option<String> {
    let name = name_of(path);
    let lower = name.to_lowercase();
    match lower.as_str() {
        "makefile" | "gnumakefile" => return Some("make".into()),
        "dockerfile" => return Some("dockerfile".into()),
        "cargo.lock" | "gemfile" | "rakefile" => {
            return Some(
                if lower == "cargo.lock" {
                    "toml"
                } else {
                    "ruby"
                }
                .into(),
            );
        }
        ".gitignore" | ".dockerignore" | ".npmignore" => return Some("gitignore".into()),
        _ => {}
    }
    let ext = lower.rsplit_once('.').map(|(_, ext)| ext)?;
    Some(
        match ext {
            "mjs" | "cjs" => "js",
            "jsonc" | "json5" => "json",
            "yml" => "yaml",
            "zsh" | "bash" => "sh",
            other => other,
        }
        .to_owned(),
    )
}

/// The look of a file or folder in the tree and on its tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconKind {
    Folder,
    Markdown,
    Image,
    Config,
    Shell,
    Code,
    Text,
    Other,
}

pub fn icon_kind(path: &str) -> IconKind {
    if is_markdown(path) {
        return IconKind::Markdown;
    }
    let lower = name_of(path).to_lowercase();
    let ext = lower.rsplit_once('.').map(|(_, ext)| ext).unwrap_or("");
    match ext {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico" | "bmp" | "avif" => IconKind::Image,
        "json" | "jsonc" | "json5" | "toml" | "yaml" | "yml" | "ini" | "env" | "lock"
        | "editorconfig" => IconKind::Config,
        "sh" | "bash" | "zsh" | "fish" | "ps1" | "bat" => IconKind::Shell,
        "txt" | "log" | "csv" | "tsv" | "rtf" => IconKind::Text,
        "rs" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "py" | "go" | "rb" | "java" | "kt"
        | "swift" | "c" | "h" | "cc" | "cpp" | "hpp" | "cs" | "php" | "lua" | "sql" | "html"
        | "css" | "scss" | "vue" | "svelte" | "zig" | "ex" | "exs" | "proto" | "graphql" => {
            IconKind::Code
        }
        _ if lower.starts_with(".git") || lower == "dockerfile" || lower == "makefile" => {
            IconKind::Config
        }
        _ => IconKind::Other,
    }
}

/// `1536` → `1.5 KB`.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024. && unit + 1 < UNITS.len() {
        value /= 1024.;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// `my%20file.md` → `my file.md` (anything that is not a valid escape stays as it is).
fn decode_percent(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2]))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// What a markdown link inside `from` points at: a path relative to the workspace root, or `None`
/// for web links, anchors and anything that leaves the workspace.
pub fn resolve_link(from: &str, href: &str) -> Option<String> {
    let href = href.trim();
    if href.is_empty() || href.starts_with('#') || href.starts_with("//") {
        return None;
    }
    // `https:`, `mailto:`, `file:`, … (a drive-less relative path never has a scheme).
    if let Some((scheme, _)) = href.split_once(':')
        && !scheme.is_empty()
        && scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return None;
    }
    let target = decode_percent(href.split(['#', '?']).next().unwrap_or(""));
    let target = target.as_str();
    if target.is_empty() {
        return None;
    }
    let mut parts: Vec<&str> = if target.starts_with('/') {
        Vec::new()
    } else {
        parent_of(from)
            .split('/')
            .filter(|s| !s.is_empty())
            .collect()
    };
    for segment in target.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

// ---- tabs -------------------------------------------------------------------------------------

/// A tab of the main view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TabId {
    Chat,
    File(FileRef),
}

/// A tab as the tab bar draws it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabInfo {
    pub id: TabId,
    /// The file's name.
    pub label: String,
    /// Set when another open file has the same name: the folder it is in.
    pub detail: Option<String>,
    pub active: bool,
}

#[derive(Debug)]
struct OpenFile {
    file: FileRef,
    mode: ViewMode,
}

/// One thread's open files, in tab order, and which tab is up.
#[derive(Debug, Default)]
struct ThreadFiles {
    open: Vec<OpenFile>,
    /// `None`: the chat.
    active: Option<FileRef>,
}

/// What the right panel shows: the thread's changes, its project's file tree or its tasks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PanelView {
    #[default]
    Changes,
    Files,
    /// The tasks and subagents the selected thread started.
    Tasks,
    /// What is left to fix on the selected thread's pull request.
    PullRequest,
}

/// The right panel: whether it is open, and the view it was last on (kept while it is closed, so
/// it opens on that view again).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RightPanel {
    pub open: bool,
    pub view: PanelView,
}

impl RightPanel {
    /// The file tree is on screen.
    pub fn shows_files(&self) -> bool {
        self.open && self.view == PanelView::Files
    }

    /// The diff is on screen.
    pub fn shows_changes(&self) -> bool {
        self.open && self.view == PanelView::Changes
    }

    /// The tasks list is on screen.
    pub fn shows_tasks(&self) -> bool {
        self.open && self.view == PanelView::Tasks
    }

    /// The pull request is on screen.
    pub fn shows_pull_request(&self) -> bool {
        self.open && self.view == PanelView::PullRequest
    }
}

#[derive(Debug, Default)]
pub struct FilesState {
    panel: RightPanel,
    trees: HashMap<WorkspaceRoot, FileTree>,
    tabs: HashMap<ThreadId, ThreadFiles>,
    docs: HashMap<FileRef, FileDoc>,
}

fn list_command(root: &WorkspaceRoot, directory: String) -> Command {
    Command::ListDirectory {
        environment_id: root.environment_id.clone(),
        cwd: root.cwd.clone(),
        directory,
    }
}

fn read_command(thread: &ThreadId, file: &FileRef) -> Command {
    if image_mime(&file.path).is_some() {
        return Command::ReadImage {
            environment_id: file.root.environment_id.clone(),
            cwd: file.root.cwd.clone(),
            thread_id: thread.clone(),
            path: file.path.clone(),
        };
    }
    Command::ReadFile {
        environment_id: file.root.environment_id.clone(),
        cwd: file.root.cwd.clone(),
        path: file.path.clone(),
    }
}

impl FilesState {
    pub fn panel(&self) -> RightPanel {
        self.panel
    }

    pub fn tree(&self, root: &WorkspaceRoot) -> Option<&FileTree> {
        self.trees.get(root)
    }

    pub fn doc(&self, file: &FileRef) -> Option<&FileDoc> {
        self.docs.get(file)
    }

    fn tree_mut(&mut self, root: &WorkspaceRoot) -> &mut FileTree {
        self.trees.entry(root.clone()).or_default()
    }

    fn list_all(root: &WorkspaceRoot, dirs: Vec<String>) -> Vec<Command> {
        dirs.into_iter().map(|d| list_command(root, d)).collect()
    }

    /// Opens the right panel on `view`; showing the files lists the top level of `root` if it has
    /// not been.
    pub fn show_panel(&mut self, view: PanelView, root: Option<&WorkspaceRoot>) -> Vec<Command> {
        self.panel = RightPanel { open: true, view };
        self.list_visible_tree(root)
    }

    /// Closes the right panel; it opens on the same view again.
    pub fn close_panel(&mut self) {
        self.panel.open = false;
    }

    /// Opens the panel on the view it was last on, or closes it.
    pub fn toggle_panel(&mut self, root: Option<&WorkspaceRoot>) -> Vec<Command> {
        self.panel.open = !self.panel.open;
        self.list_visible_tree(root)
    }

    /// Lists the top level of `root` when the file tree is on screen and has not been listed.
    pub fn list_visible_tree(&mut self, root: Option<&WorkspaceRoot>) -> Vec<Command> {
        match root {
            Some(root) if self.panel.shows_files() => {
                let dirs = self.tree_mut(root).open_root();
                Self::list_all(root, dirs)
            }
            _ => Vec::new(),
        }
    }

    pub fn toggle_dir(&mut self, root: &WorkspaceRoot, dir: &str) -> Vec<Command> {
        let dirs = self.tree_mut(root).toggle(dir);
        Self::list_all(root, dirs)
    }

    pub fn refresh_tree(&mut self, root: &WorkspaceRoot) -> Vec<Command> {
        let dirs = self.tree_mut(root).refresh();
        Self::list_all(root, dirs)
    }

    /// Shows `file` in the tree: the right panel on Files, its folders open.
    pub fn reveal(&mut self, file: &FileRef) -> Vec<Command> {
        self.panel = RightPanel {
            open: true,
            view: PanelView::Files,
        };
        let dirs = self.tree_mut(&file.root).reveal(&file.path);
        Self::list_all(&file.root, dirs)
    }

    pub fn apply_listing(
        &mut self,
        root: &WorkspaceRoot,
        dir: &str,
        result: Result<Vec<FileEntry>, String>,
    ) {
        self.tree_mut(root).apply(dir, result);
    }

    pub fn apply_read(&mut self, file: &FileRef, result: Result<FileBody, String>) {
        // Only files somebody has open are kept (a late answer for a closed tab is dropped).
        if let Some(doc) = self.docs.get_mut(file) {
            doc.finish(result);
        }
    }

    // ---- tabs

    /// Opens `file` in a tab of `thread` (or brings its tab up) and reads it.
    pub fn open_file(&mut self, thread: &ThreadId, file: FileRef) -> Vec<Command> {
        let files = self.tabs.entry(thread.clone()).or_default();
        if !files.open.iter().any(|o| o.file == file) {
            files.open.push(OpenFile {
                file: file.clone(),
                mode: ViewMode::default(),
            });
        }
        files.active = Some(file.clone());
        self.read(thread, &file)
    }

    /// Reads `file` again (starting its record if it has none).
    fn read(&mut self, thread: &ThreadId, file: &FileRef) -> Vec<Command> {
        let doc = self.docs.entry(file.clone()).or_default();
        doc.pending += 1;
        doc.loading = true;
        vec![read_command(thread, file)]
    }

    /// Brings a tab up; a file is read again, as it may have changed.
    pub fn activate(&mut self, thread: &ThreadId, tab: &TabId) -> Vec<Command> {
        let Some(files) = self.tabs.get_mut(thread) else {
            return Vec::new();
        };
        match tab {
            TabId::Chat => {
                files.active = None;
                Vec::new()
            }
            TabId::File(file) if files.open.iter().any(|o| &o.file == file) => {
                files.active = Some(file.clone());
                let file = file.clone();
                self.read(thread, &file)
            }
            TabId::File(_) => Vec::new(),
        }
    }

    /// Moves to the next (or, with a negative `delta`, previous) tab, the chat being first.
    pub fn activate_adjacent(&mut self, thread: &ThreadId, delta: isize) -> Vec<Command> {
        let tabs = self.tab_ids(thread);
        let current = tabs
            .iter()
            .position(|t| *t == self.active_tab(thread))
            .unwrap_or(0) as isize;
        let next = (current + delta).rem_euclid(tabs.len() as isize) as usize;
        match tabs.get(next) {
            Some(tab) if tabs.len() > 1 => self.activate(thread, &tab.clone()),
            _ => Vec::new(),
        }
    }

    /// Closes a file's tab. If it was up, the tab that slides into its place is (else the one to
    /// its left, else the chat).
    pub fn close_file(&mut self, thread: &ThreadId, file: &FileRef) {
        let Some(files) = self.tabs.get_mut(thread) else {
            return;
        };
        let Some(ix) = files.open.iter().position(|o| &o.file == file) else {
            return;
        };
        files.open.remove(ix);
        if files.active.as_ref() == Some(file) {
            files.active = files
                .open
                .get(ix)
                .or_else(|| ix.checked_sub(1).and_then(|prev| files.open.get(prev)))
                .map(|o| o.file.clone());
        }
        self.drop_unused(file);
    }

    /// Closes the file tab that is up. `false` when the chat is.
    pub fn close_active(&mut self, thread: &ThreadId) -> bool {
        match self.active_tab(thread) {
            TabId::File(file) => {
                self.close_file(thread, &file);
                true
            }
            TabId::Chat => false,
        }
    }

    /// Closes every file tab but `keep`.
    pub fn close_others(&mut self, thread: &ThreadId, keep: &FileRef) {
        let others: Vec<FileRef> = self
            .tabs
            .get(thread)
            .map(|f| {
                f.open
                    .iter()
                    .filter(|o| &o.file != keep)
                    .map(|o| o.file.clone())
                    .collect()
            })
            .unwrap_or_default();
        for file in others {
            self.close_file(thread, &file);
        }
    }

    fn drop_unused(&mut self, file: &FileRef) {
        if !self
            .tabs
            .values()
            .any(|f| f.open.iter().any(|o| &o.file == file))
        {
            self.docs.remove(file);
        }
    }

    pub fn forget_thread(&mut self, thread: &ThreadId) {
        if let Some(files) = self.tabs.remove(thread) {
            for open in files.open {
                self.drop_unused(&open.file);
            }
        }
    }

    pub fn active_tab(&self, thread: &ThreadId) -> TabId {
        self.tabs
            .get(thread)
            .and_then(|f| f.active.clone())
            .map_or(TabId::Chat, TabId::File)
    }

    /// The file tab that is up.
    pub fn active_file(&self, thread: &ThreadId) -> Option<&FileRef> {
        self.tabs.get(thread)?.active.as_ref()
    }

    fn tab_ids(&self, thread: &ThreadId) -> Vec<TabId> {
        let mut tabs = vec![TabId::Chat];
        if let Some(files) = self.tabs.get(thread) {
            tabs.extend(files.open.iter().map(|o| TabId::File(o.file.clone())));
        }
        tabs
    }

    pub fn has_open_files(&self, thread: &ThreadId) -> bool {
        self.tabs.get(thread).is_some_and(|f| !f.open.is_empty())
    }

    /// The tab bar: the chat, then one tab per open file. Empty when no file is open.
    pub fn tabs(&self, thread: &ThreadId) -> Vec<TabInfo> {
        let Some(files) = self.tabs.get(thread).filter(|f| !f.open.is_empty()) else {
            return Vec::new();
        };
        let active = self.active_tab(thread);
        let mut tabs = vec![TabInfo {
            id: TabId::Chat,
            label: "Chat".into(),
            detail: None,
            active: active == TabId::Chat,
        }];
        for open in &files.open {
            let twin = files
                .open
                .iter()
                .any(|o| o.file != open.file && o.file.name() == open.file.name());
            let id = TabId::File(open.file.clone());
            tabs.push(TabInfo {
                label: open.file.name().to_owned(),
                detail: (twin && !open.file.parent().is_empty())
                    .then(|| open.file.parent().to_owned()),
                active: id == active,
                id,
            });
        }
        tabs
    }

    pub fn mode(&self, thread: &ThreadId, file: &FileRef) -> ViewMode {
        self.tabs
            .get(thread)
            .and_then(|f| f.open.iter().find(|o| &o.file == file))
            .map_or_else(ViewMode::default, |o| o.mode)
    }

    pub fn set_mode(&mut self, thread: &ThreadId, file: &FileRef, mode: ViewMode) {
        if let Some(open) = self
            .tabs
            .get_mut(thread)
            .and_then(|f| f.open.iter_mut().find(|o| &o.file == file))
        {
            open.mode = mode;
        }
    }

    /// Reads the file that is up again (the agent may have changed it).
    pub fn reload_active(&mut self, thread: &ThreadId) -> Vec<Command> {
        match self.active_file(thread).cloned() {
            Some(file) => self.read(thread, &file),
            None => Vec::new(),
        }
    }
}

// ---- AppState glue ----------------------------------------------------------------------------

impl AppState {
    /// The folder `id`'s files are in: its worktree, else its project's folder.
    pub fn file_root_of(&self, id: &ThreadId) -> Option<WorkspaceRoot> {
        let thread = self.threads.get(id)?;
        let project = self.project(&thread.project_id)?;
        Some(WorkspaceRoot {
            environment_id: project.environment_id.clone(),
            cwd: thread
                .worktree_path
                .clone()
                .unwrap_or_else(|| project.workspace_root.clone()),
        })
    }

    /// The selected thread's files' folder.
    pub fn selected_file_root(&self) -> Option<WorkspaceRoot> {
        self.file_root_of(self.selected.as_ref()?)
    }

    pub fn files(&self) -> &FilesState {
        &self.files
    }

    pub fn files_mut(&mut self) -> &mut FilesState {
        &mut self.files
    }

    /// The right panel: open or not, and which view it is on.
    /// The panel as the selected thread has it: one without a pull request shows its changes
    /// in that tab's place, and the next one that has a pull request shows it again.
    pub fn right_panel(&self) -> RightPanel {
        let mut panel = self.files.panel();
        if panel.view == PanelView::PullRequest
            && !self.has_pull_request_tab(self.selected.as_ref())
        {
            panel.view = PanelView::Changes;
        }
        panel
    }

    /// Opens the right panel on `view` (the Files view lists the selected thread's folder).
    pub fn show_right_panel(&mut self, view: PanelView) -> Vec<Command> {
        let root = self.selected_file_root();
        self.files.show_panel(view, root.as_ref())
    }

    pub fn close_right_panel(&mut self) {
        self.files.close_panel();
    }

    /// Opens the right panel on the view it was last on, or closes it.
    pub fn toggle_right_panel(&mut self) -> Vec<Command> {
        let root = self.selected_file_root();
        self.files.toggle_panel(root.as_ref())
    }

    /// Lists the selected thread's top level once the file tree is up for a new selection.
    pub fn ensure_tree(&mut self) -> Vec<Command> {
        let root = self.selected_file_root();
        self.files.list_visible_tree(root.as_ref())
    }

    pub fn toggle_file_dir(&mut self, dir: &str) -> Vec<Command> {
        match self.selected_file_root() {
            Some(root) => self.files.toggle_dir(&root, dir),
            None => Vec::new(),
        }
    }

    pub fn refresh_file_tree(&mut self) -> Vec<Command> {
        match self.selected_file_root() {
            Some(root) => self.files.refresh_tree(&root),
            None => Vec::new(),
        }
    }

    /// Opens `path` (relative to the selected thread's folder) in a tab.
    pub fn open_file(&mut self, path: &str) -> Vec<Command> {
        let (Some(thread), Some(root)) = (self.selected.clone(), self.selected_file_root()) else {
            return Vec::new();
        };
        self.files.open_file(&thread, FileRef::new(&root, path))
    }

    pub fn reveal_file(&mut self, file: &FileRef) -> Vec<Command> {
        self.files.reveal(file)
    }

    pub fn activate_tab(&mut self, tab: &TabId) -> Vec<Command> {
        match self.selected.clone() {
            Some(thread) => self.files.activate(&thread, tab),
            None => Vec::new(),
        }
    }

    pub fn close_file_tab(&mut self, file: &FileRef) -> Vec<Command> {
        let Some(thread) = self.selected.clone() else {
            return Vec::new();
        };
        let was_up = self.files.active_file(&thread) == Some(file);
        self.files.close_file(&thread, file);
        if was_up {
            // The tab that took its place shows what is on disk now.
            self.files.reload_active(&thread)
        } else {
            Vec::new()
        }
    }

    /// ⌘W: closes the file tab that is up. `None` when the chat is up (nothing to close).
    pub fn close_active_file_tab(&mut self) -> Option<Vec<Command>> {
        let thread = self.selected.clone()?;
        if !self.files.close_active(&thread) {
            return None;
        }
        Some(self.files.reload_active(&thread))
    }

    /// The tab bar of the selected thread (empty when it has no file open).
    pub fn file_tabs(&self) -> Vec<TabInfo> {
        self.selected
            .as_ref()
            .map(|t| self.files.tabs(t))
            .unwrap_or_default()
    }

    /// The file tab that is up in the selected thread.
    pub fn active_file(&self) -> Option<&FileRef> {
        self.files.active_file(self.selected.as_ref()?)
    }

    /// Reads again what the agent may just have changed: the open folders and the file in view.
    pub fn refresh_files_after_turn(&mut self, thread: &ThreadId) -> Vec<Command> {
        let mut commands = self.files.reload_active(thread);
        if self.selected.as_ref() == Some(thread)
            && self.files.panel().shows_files()
            && let Some(root) = self.file_root_of(thread)
        {
            commands.extend(self.files.refresh_tree(&root));
        }
        commands
    }
}

#[cfg(test)]
mod tests;

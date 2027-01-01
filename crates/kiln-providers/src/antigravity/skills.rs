//! The skills Antigravity would load (T3's `AntigravitySkills.ts` `discoverAntigravitySkills`):
//! the native skill roots, the folders `skills.json` declares, and the profile's plugins. ACP
//! reports none of them, so they are read from disk, within T3's limits.

use std::collections::{BTreeMap, HashSet};
use std::fs::Metadata;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;
use yaml_rust2::parser::{Event, MarkedEventReceiver, Parser};
use yaml_rust2::scanner::{Marker, TScalarStyle};

use crate::models::ProviderSkill;

const MAX_SKILL_BYTES: u64 = 1_000_000;
const MAX_SCAN_BYTES: u64 = 8_000_000;
const MAX_SCAN_ENTRIES: usize = 10_000;
const MAX_INHERIT_DEPTH: usize = 10;
/// Typical front matter fits in one chunk, so most skills cost about this much of the budget.
const READ_CHUNK_BYTES: usize = 1024;
/// `ANTIGRAVITY_PLUGIN_MANIFEST_PATHS`: agy reads only the first present.
const MANIFESTS: [&str; 3] = [
    ".antigravity-plugin/plugin.json",
    ".gemini-plugin/plugin.json",
    "plugin.json",
];
/// agy ignores `skills` in an Agent Plugins manifest.
const AGENT_PLUGINS_SCHEMA_PREFIX: &str = "https://agent-plugins.org/schemas/";

/// Where to look.
pub struct Folders<'a> {
    /// The workspace; `None` for what is on offer in every workspace.
    pub cwd: Option<&'a Path>,
    pub user_home: &'a Path,
    /// The instance's `GEMINI_HOME`, where agy loads plugins from.
    pub profile: &'a Path,
}

/// A scan that cannot vouch for a complete list.
#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    #[error("Antigravity skill discovery exceeded its scan limit at '{}'.", .0.display())]
    Budget(PathBuf),
    #[error("Antigravity could not read skills at '{path}': {error}", path = .0.display(), error = .1)]
    Filesystem(PathBuf, io::Error),
}

type Result<T> = std::result::Result<T, ScanError>;

/// The skills on offer, the first found of each name, in name order.
pub fn discover(folders: &Folders<'_>) -> Result<Vec<ProviderSkill>> {
    let mut scan = Scan {
        bytes: MAX_SCAN_BYTES,
        entries: MAX_SCAN_ENTRIES,
        skills: BTreeMap::new(),
    };
    let gemini = folders.user_home.join(".gemini");
    // `~/.agents/skills` is not among these: `.agents/skills` is a project's.
    let project = |tail: &str| folders.cwd.map(|cwd| resolve(cwd, tail));
    let roots = [
        (Some(gemini.join("config/skills")), "user", Mode::Directory),
        (project(".gemini/skills"), "project", Mode::Directory),
        (
            Some(gemini.join("antigravity-cli/skills")),
            "user",
            Mode::Directory,
        ),
        (project(".agents/skills"), "project", Mode::AgentRoot),
        (project(".agent/skills"), "project", Mode::AgentRoot),
    ];
    for (root, scope, mode) in roots {
        if let Some(root) = root {
            scan.directory(&root, scope, mode, &Filter::default(), None)?;
        }
    }

    let mut configs = Vec::new();
    if let Some(cwd) = folders.cwd {
        for tail in [".agents/skills.json", ".agent/skills.json"] {
            configs.push((resolve(cwd, tail), cwd.to_owned(), "project"));
        }
    }
    // agy loads the profile's; `~/.gemini`'s is only linked into a profile at launch.
    for home in [folders.profile, &gemini] {
        let base = home.join("config");
        configs.push((base.join("skills.json"), base, "user"));
    }
    for (config, base, scope) in configs {
        scan.config(
            &config,
            &base,
            scope,
            &Filter::default(),
            &HashSet::new(),
            0,
        )?;
    }

    scan.plugins(&folders.profile.join("config"))?;

    let mut skills: Vec<ProviderSkill> = scan.skills.into_values().collect();
    skills.sort_by_cached_key(|skill| locale_key(&skill.name));
    Ok(skills)
}

/// `localeCompare` as far as skill names go: punctuation, then digits, then letters whatever
/// their case or accents; between names that differ in nothing else, unaccented and lower case
/// first.
fn locale_key(name: &str) -> (Vec<(u8, char)>, String, Vec<bool>) {
    // ICU's order of the punctuation a name is likely to have.
    const PUNCTUATION: &str = " _-,;:!?.";
    let decomposed: String = name.nfd().collect();
    let letters = decomposed.chars().filter(|c| !is_combining_mark(*c));
    let primary = letters.map(|c| {
        let c = c.to_lowercase().next().unwrap_or(c);
        match PUNCTUATION.chars().position(|p| p == c) {
            Some(rank) => (rank as u8, c),
            None if c.is_alphabetic() => (u8::MAX, c),
            None if c.is_numeric() => (u8::MAX - 1, c),
            None => (u8::MAX - 2, c),
        }
    });
    let primary = primary.collect();
    let marks = decomposed
        .chars()
        .filter(|c| is_combining_mark(*c))
        .collect();
    (
        primary,
        marks,
        name.chars().map(char::is_uppercase).collect(),
    )
}

/// `path.resolve(base, path)`: lexical, so a link is not followed before `..`.
fn resolve(base: &Path, path: impl AsRef<Path>) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in base.join(path).components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other),
        }
    }
    resolved
}

/// Nothing there, and a link loop, which leads nowhere either, are answers; any other failure
/// is not.
fn if_present<T>(path: &Path, result: io::Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound || is_loop(&error) => Ok(None),
        Err(error) => Err(ScanError::Filesystem(path.to_owned(), error)),
    }
}

#[cfg(unix)]
fn is_loop(error: &io::Error) -> bool {
    error.raw_os_error() == Some(libc::ELOOP)
}

#[cfg(not(unix))]
fn is_loop(_: &io::Error) -> bool {
    false
}

fn stat(path: &Path) -> Result<Option<Metadata>> {
    if_present(path, std::fs::metadata(path))
}

/// The entry names, in order. `None`: nothing there.
fn list(directory: &Path) -> Result<Option<Vec<String>>> {
    let read = std::fs::read_dir(directory).and_then(|entries| {
        entries
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect::<io::Result<Vec<_>>>()
    });
    let mut names = if_present(directory, read)?;
    if let Some(names) = &mut names {
        names.sort();
    }
    Ok(names)
}

/// How a folder is searched.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// A skill, or a folder of skills.
    Directory,
    /// `.agents/skills`: always a folder of skills.
    AgentRoot,
    /// An entry of a folder of skills: a skill or nothing.
    Child,
    /// Declared by a manifest: may also be the `SKILL.md` itself.
    Manifest,
}

/// The entry names a `skills.json` chain lets through.
#[derive(Clone, Default)]
struct Filter {
    include: Vec<Vec<String>>,
    exclude: Vec<String>,
}

impl Filter {
    fn lets(&self, path: &Path) -> bool {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        self.lets_name(&name)
    }

    fn lets_name(&self, name: &str) -> bool {
        self.include
            .iter()
            .all(|group| group.iter().any(|n| n == name))
            && !self.exclude.iter().any(|n| n == name)
    }

    fn narrowed(&self, entry: &Declared) -> Filter {
        let mut filter = self.clone();
        if let Some(only) = entry.include_only.as_ref().filter(|only| !only.is_empty()) {
            filter.include.push(only.clone());
        }
        filter
            .exclude
            .extend(entry.exclude.iter().flatten().cloned());
        filter
    }
}

#[derive(Deserialize)]
struct SkillsConfig {
    inherits: Option<Vec<Declared>>,
    entries: Option<Vec<Declared>>,
}

#[derive(Deserialize)]
struct Declared {
    path: String,
    include_only: Option<Vec<String>>,
    exclude: Option<Vec<String>>,
}

struct Scan {
    bytes: u64,
    entries: usize,
    skills: BTreeMap<String, ProviderSkill>,
}

impl Scan {
    /// The bytes of a file small enough to be read whole, charged to the budget.
    fn read(&mut self, path: &Path, size: u64) -> Result<Option<String>> {
        if size > MAX_SKILL_BYTES.min(self.bytes) {
            return Err(ScanError::Budget(path.to_owned()));
        }
        let Some(bytes) = if_present(path, std::fs::read(path))? else {
            return Ok(None);
        };
        self.bytes = self.bytes.saturating_sub(bytes.len() as u64);
        Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// A skill file up to the end of its front matter, so that bodies cost nothing.
    fn front_matter(&mut self, path: &Path) -> Result<Option<String>> {
        if !stat(path)?.is_some_and(|info| info.is_file()) {
            return Ok(None);
        }
        let limit = MAX_SKILL_BYTES.min(self.bytes);
        let Some(file) = if_present(path, std::fs::File::open(path))? else {
            return Ok(None);
        };
        let mut file = file.take(limit + 1);
        let mut bytes = Vec::new();
        let mut chunk = [0; READ_CHUNK_BYTES];
        let (mut dashes, mut markers, mut end) = (0, 0, None);
        while end.is_none() {
            let read = file
                .read(&mut chunk)
                .map_err(|error| ScanError::Filesystem(path.to_owned(), error))?;
            if read == 0 {
                break;
            }
            for (offset, byte) in chunk[..read].iter().enumerate() {
                dashes = if *byte == b'-' { dashes + 1 } else { 0 };
                if dashes == 3 {
                    dashes = 0;
                    markers += 1;
                    if markers == 2 {
                        end = Some(bytes.len() + offset + 1);
                        break;
                    }
                }
            }
            bytes.extend_from_slice(&chunk[..read]);
        }
        self.bytes = self.bytes.saturating_sub(bytes.len() as u64);
        let end = end.unwrap_or(bytes.len());
        if end as u64 > limit {
            return Err(ScanError::Budget(path.to_owned()));
        }
        Ok(Some(String::from_utf8_lossy(&bytes[..end]).into_owned()))
    }

    fn add(&mut self, path: &Path, scope: &str, plugin: Option<&str>) -> Result<()> {
        let Some(file) = path.file_name().and_then(|n| n.to_str()) else {
            return Ok(());
        };
        if !file.eq_ignore_ascii_case("skill.md") || !file.ends_with(".md") {
            return Ok(());
        }
        let Some(contents) = self.front_matter(path)? else {
            return Ok(());
        };
        let Some((name, description)) = parse_skill(&contents, &file[..file.len() - 3]) else {
            return Ok(());
        };
        self.skills
            .entry(name.clone())
            .or_insert_with(|| ProviderSkill {
                display_name: plugin.map(|plugin| format!("{plugin}:{name}")),
                name,
                description,
                path: path.display().to_string(),
                scope: Some(scope.to_owned()),
                enabled: true,
                short_description: None,
                user_invocation_only: None,
                user_invocable: None,
            });
        Ok(())
    }

    fn spend_entries(&mut self, count: usize, at: &Path) -> Result<()> {
        self.entries = self
            .entries
            .checked_sub(count)
            .ok_or_else(|| ScanError::Budget(at.to_owned()))?;
        Ok(())
    }

    fn directory(
        &mut self,
        directory: &Path,
        scope: &str,
        mode: Mode,
        filter: &Filter,
        plugin: Option<&str>,
    ) -> Result<()> {
        let Some(info) = stat(directory)? else {
            return Ok(());
        };
        if info.is_file() && mode == Mode::Manifest {
            self.spend_entries(1, directory)?;
            if directory.parent().is_some_and(|folder| filter.lets(folder)) {
                self.add(directory, scope, plugin)?;
            }
            return Ok(());
        }
        if !info.is_dir() {
            return Ok(());
        }
        let Some(mut names) = list(directory)? else {
            return Ok(());
        };
        self.spend_entries(names.len(), directory)?;
        let skill_file = names.iter().find(|n| n.eq_ignore_ascii_case("skill.md"));
        if let Some(file) = skill_file.filter(|_| mode != Mode::AgentRoot) {
            if filter.lets(directory) {
                self.add(&directory.join(file), scope, plugin)?;
            }
            return Ok(());
        }
        if mode == Mode::Child {
            return Ok(());
        }
        names.retain(|name| filter.lets_name(name));
        names.sort_by_cached_key(|name| path_sort_key(name));
        for name in names {
            let child = directory.join(name);
            self.directory(&child, scope, Mode::Child, &Filter::default(), plugin)?;
        }
        Ok(())
    }

    fn config(
        &mut self,
        config: &Path,
        base: &Path,
        scope: &str,
        filter: &Filter,
        visited: &HashSet<PathBuf>,
        depth: usize,
    ) -> Result<()> {
        if depth > MAX_INHERIT_DEPTH || visited.contains(config) {
            return Ok(());
        }
        let Some(info) = stat(config)?.filter(Metadata::is_file) else {
            return Ok(());
        };
        let Some(raw) = self.read(config, info.len())? else {
            return Ok(());
        };
        let Ok(parsed) = serde_json::from_str::<SkillsConfig>(&raw) else {
            return Ok(());
        };
        let mut visited = visited.clone();
        visited.insert(config.to_owned());
        // agy does not expand `~`: such a path stays relative to `base`.
        for inherited in parsed.inherits.iter().flatten() {
            let path = resolve(base, &inherited.path);
            let folder = path.parent().unwrap_or(&path).to_owned();
            let filter = filter.narrowed(inherited);
            self.config(&path, &folder, scope, &filter, &visited, depth + 1)?;
        }
        for entry in parsed.entries.iter().flatten() {
            let path = resolve(base, &entry.path);
            self.directory(&path, scope, Mode::Manifest, &filter.narrowed(entry), None)?;
        }
        Ok(())
    }

    fn plugins(&mut self, config: &Path) -> Result<()> {
        let directory = config.join("plugins");
        let Some(plugins) = list(&directory)?.filter(|plugins| !plugins.is_empty()) else {
            return Ok(());
        };
        let preferences = plugin_preferences(&config.join("config.json"))?;
        for plugin in plugins {
            let enabled = preferences.get(&plugin).copied().flatten();
            if enabled == Some(false) {
                continue;
            }
            let root = directory.join(&plugin);
            if !stat(&root)?.is_some_and(|info| info.is_dir()) {
                continue;
            }
            let Some(declared) = self.plugin_skill_paths(&root, enabled)? else {
                continue;
            };
            let all = Filter::default();
            let default = root.join("skills");
            self.directory(&default, "user", Mode::Directory, &all, Some(&plugin))?;
            for path in declared {
                self.directory(&path, "user", Mode::Manifest, &all, Some(&plugin))?;
            }
        }
        Ok(())
    }

    /// What a plugin's manifest adds to its `skills/` folder. `None`: agy skips the plugin.
    fn plugin_skill_paths(
        &mut self,
        root: &Path,
        enabled: Option<bool>,
    ) -> Result<Option<Vec<PathBuf>>> {
        for manifest in MANIFESTS {
            let path = root.join(manifest);
            let Some(info) = stat(&path)?.filter(Metadata::is_file) else {
                continue;
            };
            let Some(raw) = self.read(&path, info.len())? else {
                return Ok(None);
            };
            let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
            let Some((schema, disabled, skills)) = parse_manifest(raw) else {
                return Ok(None);
            };
            if disabled && enabled != Some(true) {
                return Ok(None);
            }
            if schema.is_some_and(|s| s.starts_with(AGENT_PLUGINS_SCHEMA_PREFIX)) {
                return Ok(Some(Vec::new()));
            }
            return Ok(Some(skills.iter().map(|s| resolve(root, s)).collect()));
        }
        Ok(None)
    }
}

/// `$schema`, `disabled` and `skills`; `None` when they are not what agy reads.
fn parse_manifest(raw: &str) -> Option<(Option<String>, bool, Vec<String>)> {
    let manifest: Value = serde_json::from_str(raw).ok()?;
    let manifest = manifest.as_object()?;
    let disabled = match manifest.get("disabled") {
        None => false,
        Some(value) => value.as_bool()?,
    };
    let skills = match manifest.get("skills") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(path)) => vec![path.clone()],
        Some(value) => Vec::<String>::deserialize(value).ok()?,
    };
    let schema = manifest.get("$schema").and_then(Value::as_str);
    Some((schema.map(str::to_owned), disabled, skills))
}

/// `config.json`'s `plugins.<name>.enabled`. A file of another shape says nothing.
fn plugin_preferences(path: &Path) -> Result<BTreeMap<String, Option<bool>>> {
    #[derive(Deserialize)]
    struct Preferences {
        plugins: Option<BTreeMap<String, Value>>,
    }

    let Some(info) = stat(path)?.filter(Metadata::is_file) else {
        return Ok(BTreeMap::new());
    };
    // Bounded like the other files, but T3 does not charge it to the scan.
    if info.len() > MAX_SKILL_BYTES {
        return Err(ScanError::Budget(path.to_owned()));
    }
    let raw = if_present(path, std::fs::read(path))?.unwrap_or_default();
    let plugins = serde_json::from_slice::<Preferences>(&raw)
        .ok()
        .and_then(|preferences| preferences.plugins)
        .unwrap_or_default();
    let read = plugins.into_iter().map(|(name, plugin)| {
        let enabled = match plugin.as_object()?.get("enabled") {
            None => None,
            Some(value) => Some(value.as_bool()?),
        };
        Some((name, enabled))
    });
    Ok(read.collect::<Option<_>>().unwrap_or_default())
}

/// The native loader orders children by Go's `URL.EscapedPath` encoding.
fn path_sort_key(name: &str) -> String {
    let mut key = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b";,/:@&=+$-_.~".contains(&byte) {
            key.push(char::from(byte));
        } else {
            key.push_str(&format!("%{byte:02X}"));
        }
    }
    key
}

/// `parseSkillFrontmatter`: the name (the file's, without one) and description. `None`: agy
/// would not load it under a name the picker can write.
fn parse_skill(contents: &str, file_stem: &str) -> Option<(String, Option<String>)> {
    let start = contents.find("---")? + 3;
    let end = start + contents[start..].find("---")?;
    let mut fields = yaml_fields(contents[start..end].trim())?;
    let name = fields
        .remove("name")
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| file_stem.to_owned());
    let description = fields
        .remove("description")
        .map(|d| d.trim().to_owned())
        .filter(|d| !d.is_empty());
    (name == name.trim()).then_some((name, description))
}

/// A YAML mapping's `name` and `description`, every scalar read as text but null. `None`: not
/// YAML, not a mapping, or one of the two is not text.
fn yaml_fields(yaml: &str) -> Option<BTreeMap<String, String>> {
    let mut document = Document::default();
    Parser::new_from_str(yaml).load(&mut document, true).ok()?;
    match document.root {
        None | Some(Node::Null) => Some(BTreeMap::new()),
        Some(Node::Mapping(entries)) => {
            let mut fields = BTreeMap::new();
            let mut seen = HashSet::new();
            for (key, value) in entries {
                let Node::Text(key) = key else { continue };
                if !seen.insert(key.clone()) {
                    return None;
                }
                if key != "name" && key != "description" {
                    continue;
                }
                match value {
                    Node::Text(value) => {
                        fields.insert(key, value);
                    }
                    Node::Null => {}
                    _ => return None,
                }
            }
            Some(fields)
        }
        Some(_) => None,
    }
}

enum Node {
    Null,
    Text(String),
    Sequence,
    Mapping(Vec<(Node, Node)>),
    Alias,
}

/// Builds the document from the parser's events, which keep how each scalar was written.
#[derive(Default)]
struct Document {
    /// The collections still open, each with the entries read so far.
    open: Vec<(bool, Vec<Node>)>,
    root: Option<Node>,
}

impl Document {
    fn push(&mut self, node: Node) {
        match self.open.last_mut() {
            Some((_, entries)) => entries.push(node),
            None => self.root = Some(node),
        }
    }
}

impl MarkedEventReceiver for Document {
    fn on_event(&mut self, event: Event, _: Marker) {
        match event {
            Event::Scalar(value, style, ..) => {
                let null = style == TScalarStyle::Plain
                    && matches!(value.as_str(), "" | "~" | "null" | "Null" | "NULL");
                self.push(if null { Node::Null } else { Node::Text(value) });
            }
            Event::Alias(_) => self.push(Node::Alias),
            Event::SequenceStart(..) => self.open.push((false, Vec::new())),
            Event::MappingStart(..) => self.open.push((true, Vec::new())),
            Event::SequenceEnd | Event::MappingEnd => {
                let Some((mapping, entries)) = self.open.pop() else {
                    return;
                };
                let node = if mapping {
                    let mut entries = entries.into_iter();
                    let pairs = std::iter::from_fn(|| entries.next().zip(entries.next()));
                    Node::Mapping(pairs.collect())
                } else {
                    Node::Sequence
                };
                self.push(node);
            }
            _ => {}
        }
    }
}

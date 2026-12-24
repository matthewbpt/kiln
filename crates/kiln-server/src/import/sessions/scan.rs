//! Finding the CLI sessions on this computer (IMP2; see
//! `docs/reference/import.md`, "CLI sessions").
//!
//! Reads run on a blocking thread. A file is parsed once and kept until its size or time changes,
//! as the usage page does. No file path leaves this module's callers: they hold session ids and
//! resolve them here.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use regex::Regex;

use super::parse::{
    FileFacts, ParsedSession, Provider, codex_history_base, codex_is_subagent, parse_records,
    split_records,
};

/// Files read per root, newest first; more are reported as `truncated`.
pub const MAX_FILES_PER_ROOT: usize = 5000;
const RECENT_WINDOW: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// A transcript of screenshots can reach gigabytes; it is not read.
const MAX_FILE_BYTES: u64 = 1024 * 1024 * 1024;
/// The bytes a rewound Codex rollout may inherit from the ones it replaced.
const MAX_INHERITED_BYTES: u64 = 256 * 1024 * 1024;

/// One provider instance's config folder (`~/.claude`, `~/.codex`, or where it was moved).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    pub instance_id: String,
    pub provider: Provider,
    pub dir: PathBuf,
}

/// The roots of the enabled instances: each instance's own environment first, then the
/// server's, then the default under `home`. A folder shared by two instances is read once, and
/// the default instance (the one named after its driver) owns it.
pub fn roots(
    instances: &[crate::providers::InstanceEnv],
    process_env: &dyn Fn(&str) -> Option<PathBuf>,
    home: &Path,
) -> Vec<Root> {
    let mut tagged: Vec<(bool, Root)> = instances
        .iter()
        .filter_map(|(instance_id, driver, env)| {
            let (provider, variable, default) = match driver.as_str() {
                "claudeAgent" => (Provider::Claude, "CLAUDE_CONFIG_DIR", ".claude"),
                "codex" => (Provider::Codex, "CODEX_HOME", ".codex"),
                _ => return None,
            };
            let own = env
                .iter()
                .find(|(key, value)| key == variable && !value.is_empty())
                .map(|(_, value)| PathBuf::from(value));
            let dir = own
                .or_else(|| process_env(variable))
                .unwrap_or_else(|| home.join(default));
            let root = Root {
                instance_id: instance_id.clone(),
                provider,
                dir,
            };
            Some((instance_id == driver, root))
        })
        .collect();
    // The default instance first, so it owns a shared folder.
    tagged.sort_by_key(|(is_default, _)| !is_default);
    let mut found: Vec<Root> = tagged.into_iter().map(|(_, root)| root).collect();
    let mut seen: Vec<PathBuf> = Vec::new();
    found.retain(|root| {
        let key = std::fs::canonicalize(&root.dir).unwrap_or_else(|_| root.dir.clone());
        if seen.contains(&key) {
            false
        } else {
            seen.push(key);
            true
        }
    });
    found
}

/// A session as the list shows it. The conversation itself is read on demand.
#[derive(Clone, Debug)]
pub struct Listing {
    pub instance_id: String,
    pub provider: Provider,
    pub session_id: String,
    pub title: String,
    pub cwd: Option<String>,
    pub branch: Option<String>,
    pub started_by_app: bool,
    pub last_active: DateTime<Utc>,
    pub path: PathBuf,
    pub root_dir: PathBuf,
}

pub struct Scan {
    pub sessions: Vec<Listing>,
    pub truncated: bool,
}

struct Candidate {
    path: PathBuf,
    modified: SystemTime,
    size: u64,
}

/// What the cache keeps of a file: everything but the conversation.
type Kept = Option<Arc<ParsedSession>>;

type Cache = Mutex<HashMap<PathBuf, (u64, SystemTime, Kept)>>;

fn cache() -> &'static Cache {
    static CACHE: OnceLock<Cache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn candidates(root: &Root) -> Vec<Candidate> {
    let mut found = Vec::new();
    let mut add = |path: PathBuf| {
        if let Ok(metadata) = std::fs::metadata(&path)
            && metadata.is_file()
            && let Ok(modified) = metadata.modified()
        {
            found.push(Candidate {
                path,
                modified,
                size: metadata.len(),
            });
        }
    };
    match root.provider {
        // The `.jsonl` files directly in each project folder; `subagents/` files are nested.
        Provider::Claude => {
            for project in read_dir(&root.dir.join("projects")) {
                if !project.is_dir() {
                    continue;
                }
                for file in read_dir(&project) {
                    if file.extension().is_some_and(|e| e == "jsonl") {
                        add(file);
                    }
                }
            }
        }
        Provider::Codex => {
            let mut stack = vec![root.dir.join("sessions")];
            while let Some(dir) = stack.pop() {
                for entry in read_dir(&dir) {
                    if entry.is_dir() {
                        stack.push(entry);
                    } else if entry
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with("rollout-") && n.ends_with(".jsonl"))
                    {
                        add(entry);
                    }
                }
            }
        }
    }
    found
}

fn read_dir(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .map(|entries| entries.flatten().map(|e| e.path()).collect())
        .unwrap_or_default()
}

/// The id a rollout file name carries: the rewound rollout's own id, else its thread's.
fn rollout_id(path: &Path) -> Option<String> {
    static PATTERN: OnceLock<Regex> = OnceLock::new();
    let name = path.file_name()?.to_str()?;
    let pattern = PATTERN.get_or_init(|| {
        Regex::new(
            r"(?i)-([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})(?:_([0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}))?\.jsonl$",
        )
        .expect("a fixed pattern")
    });
    let found = pattern.captures(name)?;
    Some(
        found
            .get(2)
            .or_else(|| found.get(1))?
            .as_str()
            .to_ascii_lowercase(),
    )
}

/// The rollout files of a Codex home by id, archived ones included.
fn rollouts_by_id(home: &Path) -> HashMap<String, PathBuf> {
    let mut found = HashMap::new();
    let mut stack = vec![home.join("sessions"), home.join("archived_sessions")];
    while let Some(dir) = stack.pop() {
        for entry in read_dir(&dir) {
            if entry.is_dir() {
                stack.push(entry);
            } else if let Some(id) = rollout_id(&entry) {
                found.entry(id).or_insert(entry);
            }
        }
    }
    found
}

fn read_text(path: &Path, limit: Option<u64>) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    match limit {
        Some(limit) => file.take(limit).read_to_end(&mut bytes).ok()?,
        None => (&file).read_to_end(&mut bytes).ok()?,
    };
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// A transcript as a conversation. `None` when it is not one worth a thread, or cannot be read.
pub fn read_transcript(
    root: &Root,
    path: &Path,
    last_active: DateTime<Utc>,
) -> Option<ParsedSession> {
    let size = std::fs::metadata(path).ok()?.len();
    if size > MAX_FILE_BYTES {
        return None;
    }
    let text = read_text(path, None)?;
    let mut records = split_records(&text);
    let fallback = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if root.provider == Provider::Codex {
        if codex_is_subagent(&records) {
            return None;
        }
        // A rewound rollout inherits the start of the one it replaced; without all of it, the
        // rollout is read on its own.
        if let Some(prefix) = inherited_records(&root.dir, &records) {
            records = prefix.into_iter().chain(records).collect();
        }
    }
    parse_records(
        root.provider,
        &records,
        &FileFacts {
            fallback_session_id: &fallback,
            last_active,
        },
    )
}

fn inherited_records(home: &Path, records: &[serde_json::Value]) -> Option<Vec<serde_json::Value>> {
    let mut base = codex_history_base(records)?;
    let index = rollouts_by_id(home);
    let mut visited: Vec<String> = Vec::new();
    let mut prefixes: Vec<Vec<serde_json::Value>> = Vec::new();
    let mut budget = MAX_INHERITED_BYTES;
    loop {
        if visited.contains(&base.0) || base.1 > budget {
            return None;
        }
        let path = index.get(&base.0.to_ascii_lowercase())?;
        let text = read_text(path, Some(base.1))?;
        budget -= base.1;
        visited.push(base.0.clone());
        let inherited = split_records(&text);
        let next = codex_history_base(&inherited);
        // The rollout's own session_meta names the thread; inherited ones may name a fork parent.
        prefixes.push(
            inherited
                .into_iter()
                .filter(|r| r["type"] != "session_meta")
                .collect(),
        );
        match next {
            Some(next) => base = next,
            None => break,
        }
    }
    prefixes.reverse();
    Some(prefixes.into_iter().flatten().collect())
}

/// The newest file named after a Claude session, with its time.
pub fn claude_transcript(root: &Root, session_id: &str) -> Option<(SystemTime, PathBuf)> {
    read_dir(&root.dir.join("projects"))
        .iter()
        .map(|project| project.join(format!("{session_id}.jsonl")))
        .filter_map(|path| {
            let file = std::fs::metadata(&path).ok().filter(|m| m.is_file())?;
            Some((file.modified().ok()?, path))
        })
        .max()
}

/// Whether the root still holds a transcript of the session.
pub fn has_transcript(root: &Root, session_id: &str) -> bool {
    match root.provider {
        Provider::Claude => {
            let projects = read_dir(&root.dir.join("projects"));
            // The id inside a transcript can differ from its file name (a resumed or forked
            // one), so the parsed listing is asked as well.
            projects
                .iter()
                .any(|project| project.join(format!("{session_id}.jsonl")).is_file())
                || cache()
                    .lock()
                    .expect("session cache")
                    .iter()
                    .any(|(path, (_, _, kept))| {
                        path.starts_with(root.dir.join("projects"))
                            && path.is_file()
                            && kept.as_ref().is_some_and(|s| s.session_id == session_id)
                    })
        }
        Provider::Codex => rollouts_by_id(&root.dir).values().any(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains(session_id))
        }),
    }
}

/// Codex's thread renames: the newest non-empty name of each id wins.
fn codex_names(home: &Path) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let Some(text) = read_text(&home.join("session_index.jsonl"), Some(8 * 1024 * 1024)) else {
        return names;
    };
    for line in text.lines() {
        let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let (Some(id), Some(name)) = (entry["id"].as_str(), entry["thread_name"].as_str())
            && !name.trim().is_empty()
        {
            names.insert(id.to_owned(), name.trim().to_owned());
        }
    }
    names
}

fn parsed_listing(root: &Root, candidate: &Candidate) -> Kept {
    let held = cache()
        .lock()
        .expect("session cache")
        .get(&candidate.path)
        .cloned();
    if let Some((size, modified, kept)) = held
        && size == candidate.size
        && modified == candidate.modified
    {
        return kept;
    }
    let last_active: DateTime<Utc> = candidate.modified.into();
    let kept = read_transcript(root, &candidate.path, last_active).map(|mut session| {
        session.messages.clear();
        Arc::new(session)
    });
    cache().lock().expect("session cache").insert(
        candidate.path.clone(),
        (candidate.size, candidate.modified, kept.clone()),
    );
    kept
}

/// Whether any transcript file was written in the last 30 days: by file time only, nothing is
/// parsed (the first-run offer).
pub fn any_recent(roots: &[Root], now: SystemTime) -> bool {
    roots.iter().any(|root| {
        candidates(root).iter().any(|file| {
            now.duration_since(file.modified)
                .is_ok_and(|age| age <= RECENT_WINDOW)
        })
    })
}

/// The sessions of `roots` that read as conversations, newest first.
pub fn scan(roots: &[Root], include_older: bool, now: SystemTime) -> Scan {
    let mut truncated = false;
    let mut best: HashMap<(String, String), Listing> = HashMap::new();
    for root in roots {
        let mut files = candidates(root);
        files.sort_by(|a, b| {
            b.modified
                .cmp(&a.modified)
                .then_with(|| a.path.cmp(&b.path))
        });
        if files.len() > MAX_FILES_PER_ROOT {
            truncated = true;
            files.truncate(MAX_FILES_PER_ROOT);
        }
        let names = (root.provider == Provider::Codex).then(|| codex_names(&root.dir));
        for file in files {
            if !include_older
                && now
                    .duration_since(file.modified)
                    .is_ok_and(|age| age > RECENT_WINDOW)
            {
                break;
            }
            let Some(parsed) = parsed_listing(root, &file) else {
                continue;
            };
            let codex_name = names.as_ref().and_then(|n| n.get(&parsed.session_id));
            let listing = Listing {
                instance_id: root.instance_id.clone(),
                provider: root.provider,
                session_id: parsed.session_id.clone(),
                title: parsed.title(codex_name.map(String::as_str)),
                cwd: parsed.cwd.clone(),
                branch: parsed.branch.clone(),
                started_by_app: parsed.started_by_app,
                last_active: file.modified.into(),
                path: file.path.clone(),
                root_dir: root.dir.clone(),
            };
            // One session id in two files: the newest wins.
            let key = (listing.instance_id.clone(), listing.session_id.clone());
            match best.get(&key) {
                Some(held) if held.last_active >= listing.last_active => {}
                _ => {
                    best.insert(key, listing);
                }
            }
        }
    }
    let mut sessions: Vec<Listing> = best.into_values().collect();
    sessions.sort_by(|a, b| {
        b.last_active
            .cmp(&a.last_active)
            .then_with(|| a.session_id.cmp(&b.session_id))
    });
    Scan {
        sessions,
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(path: &Path, records: &[serde_json::Value]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text: Vec<String> = records.iter().map(|r| r.to_string()).collect();
        std::fs::write(path, text.join("\n") + "\n").unwrap();
    }

    fn claude_file(dir: &Path, project: &str, session: &str, request: &str) -> PathBuf {
        let path = dir
            .join("projects")
            .join(project)
            .join(format!("{session}.jsonl"));
        write(
            &path,
            &[
                json!({"type": "user", "timestamp": "2026-12-01T09:00:00Z", "sessionId": session,
                       "cwd": "/work/app", "entrypoint": "cli",
                       "message": {"role": "user", "content": request}}),
                json!({"type": "assistant", "timestamp": "2026-12-01T09:00:01Z",
                       "sessionId": session,
                       "message": {"role": "assistant", "model": "m",
                                   "content": [{"type": "text", "text": "ok"}]}}),
            ],
        );
        path
    }

    fn claude_root(dir: &Path) -> Root {
        Root {
            instance_id: "claudeAgent".into(),
            provider: Provider::Claude,
            dir: dir.to_path_buf(),
        }
    }

    #[test]
    fn roots_follow_the_instances_environment_then_the_servers_then_the_default() {
        let home = Path::new("/home/u");
        let none = |_: &str| None;
        let server = |name: &str| (name == "CODEX_HOME").then(|| PathBuf::from("/srv/codex"));
        let instances = vec![
            ("claudeAgent".to_owned(), "claudeAgent".to_owned(), vec![]),
            (
                "claude_work".to_owned(),
                "claudeAgent".to_owned(),
                vec![("CLAUDE_CONFIG_DIR".to_owned(), "/w/.claude".to_owned())],
            ),
            ("codex".to_owned(), "codex".to_owned(), vec![]),
            ("antigravity".to_owned(), "antigravity".to_owned(), vec![]),
        ];
        let found = roots(&instances, &server, home);
        let dirs: Vec<_> = found
            .iter()
            .map(|r| (r.instance_id.as_str(), r.dir.to_str().unwrap()))
            .collect();
        assert_eq!(
            dirs,
            [
                ("claudeAgent", "/home/u/.claude"),
                ("codex", "/srv/codex"),
                ("claude_work", "/w/.claude"),
            ]
        );
        // Two instances on one folder: the default instance owns it.
        let shared = vec![
            (
                "claude_b".to_owned(),
                "claudeAgent".to_owned(),
                vec![("CLAUDE_CONFIG_DIR".to_owned(), "/home/u/.claude".to_owned())],
            ),
            ("claudeAgent".to_owned(), "claudeAgent".to_owned(), vec![]),
        ];
        let found = roots(&shared, &none, home);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].instance_id, "claudeAgent");
    }

    #[test]
    fn claude_sessions_are_the_files_directly_in_each_project_folder() {
        let dir = tempfile::tempdir().unwrap();
        claude_file(dir.path(), "-work-app", "s1", "Fix the bug");
        // A subagent's transcript is nested and is not a session.
        write(
            &dir.path()
                .join("projects/-work-app/s1/subagents/agent-1.jsonl"),
            &[json!({"type": "user", "message": {"role": "user", "content": "x"}})],
        );
        let scan = scan(&[claude_root(dir.path())], false, SystemTime::now());
        assert_eq!(scan.sessions.len(), 1);
        let session = &scan.sessions[0];
        assert_eq!(session.session_id, "s1");
        assert_eq!(session.title, "Fix the bug");
        assert_eq!(session.cwd.as_deref(), Some("/work/app"));
        assert!(!scan.truncated);
    }

    #[test]
    fn older_sessions_wait_for_the_include_older_switch() {
        let dir = tempfile::tempdir().unwrap();
        let path = claude_file(dir.path(), "-work-app", "old", "An old request");
        let old = SystemTime::now() - Duration::from_secs(40 * 24 * 60 * 60);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let roots = [claude_root(dir.path())];
        assert!(scan(&roots, false, SystemTime::now()).sessions.is_empty());
        assert_eq!(scan(&roots, true, SystemTime::now()).sessions.len(), 1);
    }

    #[test]
    fn one_session_id_in_two_files_lists_once_from_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        let first = claude_file(dir.path(), "-a", "same", "Older copy");
        claude_file(dir.path(), "-b", "same", "Newer copy");
        std::fs::File::options()
            .write(true)
            .open(&first)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(3600))
            .unwrap();
        let found = scan(&[claude_root(dir.path())], false, SystemTime::now());
        assert_eq!(found.sessions.len(), 1);
        assert_eq!(found.sessions[0].title, "Newer copy");
    }

    #[test]
    fn codex_rollouts_are_found_by_date_and_named_by_the_session_index() {
        let dir = tempfile::tempdir().unwrap();
        let id = "019a1b2c-0000-7000-8000-000000000001";
        write(
            &dir.path().join(format!(
                "sessions/2026/12/01/rollout-2026-12-01T09-00-00-{id}.jsonl"
            )),
            &[
                json!({"type": "session_meta", "payload": {"id": id, "cwd": "/work/lib",
                       "originator": "codex_cli_rs", "source": "cli"}}),
                json!({"type": "event_msg", "timestamp": "2026-12-01T09:00:01Z",
                       "payload": {"type": "user_message", "message": "Add a flag"}}),
                json!({"type": "response_item", "timestamp": "2026-12-01T09:00:02Z",
                       "payload": {"type": "message", "role": "assistant",
                                   "content": [{"type": "output_text", "text": "Done"}]}}),
            ],
        );
        // A subagent's rollout is not a session.
        write(
            &dir.path().join("sessions/2026/12/01/rollout-2026-12-01T09-05-00-019a1b2c-0000-7000-8000-000000000002.jsonl"),
            &[json!({"type": "session_meta", "payload": {"id": "sub", "cwd": "/work/lib",
                     "source": {"subagent": {}}}}),
              json!({"type": "event_msg", "payload": {"type": "user_message", "message": "x"}})],
        );
        write(
            &dir.path().join("session_index.jsonl"),
            &[
                json!({"id": id, "thread_name": "Old name"}),
                json!({"id": id, "thread_name": "Flag work"}),
            ],
        );
        let root = Root {
            instance_id: "codex".into(),
            provider: Provider::Codex,
            dir: dir.path().to_path_buf(),
        };
        let found = scan(&[root], false, SystemTime::now());
        assert_eq!(found.sessions.len(), 1);
        assert_eq!(found.sessions[0].session_id, id);
        assert_eq!(found.sessions[0].title, "Flag work");
        assert_eq!(found.sessions[0].cwd.as_deref(), Some("/work/lib"));
    }

    #[test]
    fn a_rewound_rollout_reads_the_history_it_inherits() {
        let dir = tempfile::tempdir().unwrap();
        let base_id = "019a1b2c-0000-7000-8000-00000000000a";
        let rewound_id = "019a1b2c-0000-7000-8000-00000000000b";
        let base_path = dir.path().join(format!(
            "sessions/2026/12/01/rollout-2026-12-01T09-00-00-{base_id}.jsonl"
        ));
        let meta = json!({"type": "session_meta", "payload": {"id": base_id, "cwd": "/work/lib"}});
        let first = json!({"type": "event_msg", "timestamp": "2026-12-01T09:00:01Z",
                           "payload": {"type": "user_message", "message": "Original ask"}});
        let reply = json!({"type": "response_item", "timestamp": "2026-12-01T09:00:02Z",
                           "payload": {"type": "message", "role": "assistant",
                                       "content": [{"type": "output_text", "text": "Original reply"}]}});
        write(&base_path, &[meta.clone(), first.clone(), reply.clone()]);
        let inherited = (meta.to_string() + "\n" + &first.to_string() + "\n").len() as u64;
        write(
            &dir.path().join(format!(
                "sessions/2026/12/02/rollout-2026-12-02T09-00-00-{base_id}_{rewound_id}.jsonl"
            )),
            &[
                json!({"type": "session_meta", "payload": {"id": base_id, "cwd": "/work/lib",
                       "history_base": {"thread_id": base_id, "end_byte_offset": inherited}}}),
                json!({"type": "event_msg", "timestamp": "2026-12-02T09:00:01Z",
                       "payload": {"type": "user_message", "message": "A different follow-up"}}),
            ],
        );
        let root = Root {
            instance_id: "codex".into(),
            provider: Provider::Codex,
            dir: dir.path().to_path_buf(),
        };
        let path = dir.path().join(format!(
            "sessions/2026/12/02/rollout-2026-12-02T09-00-00-{base_id}_{rewound_id}.jsonl"
        ));
        let session =
            read_transcript(&root, &path, "2026-12-02T10:00:00Z".parse().unwrap()).unwrap();
        let texts: Vec<_> = session.messages.iter().map(|m| m.text.as_str()).collect();
        // The inherited prefix ends before the original reply.
        assert_eq!(texts, ["Original ask", "A different follow-up"]);
    }

    #[test]
    fn any_recent_looks_at_file_times_only() {
        let dir = tempfile::tempdir().unwrap();
        let roots = [claude_root(dir.path())];
        assert!(!any_recent(&roots, SystemTime::now()));
        // Not even a transcript: the file's time is all that is read.
        let path = dir.path().join("projects/-x/junk.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "not json").unwrap();
        assert!(any_recent(&roots, SystemTime::now()));
        let old = SystemTime::now() - Duration::from_secs(40 * 24 * 60 * 60);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        assert!(!any_recent(&roots, SystemTime::now()));
    }

    #[test]
    fn a_changed_file_is_read_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = claude_file(dir.path(), "-work-app", "grow", "First ask");
        let roots = [claude_root(dir.path())];
        assert_eq!(
            scan(&roots, false, SystemTime::now()).sessions[0].title,
            "First ask"
        );
        write(
            &path,
            &[
                json!({"type": "user", "timestamp": "2026-12-01T09:00:00Z", "sessionId": "grow",
                       "cwd": "/work/app", "message": {"role": "user", "content": "Second ask"}}),
                json!({"type": "assistant", "sessionId": "grow", "timestamp": "2026-12-01T09:00:03Z",
                       "message": {"role": "assistant", "model": "m",
                                   "content": [{"type": "text", "text": "a longer reply than before"}]}}),
            ],
        );
        assert_eq!(
            scan(&roots, false, SystemTime::now()).sessions[0].title,
            "Second ask"
        );
    }
}

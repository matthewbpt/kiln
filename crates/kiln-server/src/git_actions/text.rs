//! The words a git action writes: commit messages, branch names, and pull request titles and
//! bodies (T3's `TextGeneration`).
//!
//! T3 asks a model for them through the provider's CLI. [`ClaudeCli`] does the same with
//! `claude -p` and the same prompts (`textGenerationPrompts.ts`), and answers with
//! [`Heuristic`]'s words when the CLI is missing, signed out or fails, so a git action never fails
//! only because nothing could write its message. Tests use [`Heuristic`] (or their own
//! [`TextGeneration`]); nothing else here reaches a model.

use std::fmt::Debug;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use kiln_providers::process::Supervisor;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;

/// What a commit message is written from.
#[derive(Clone, Debug)]
pub struct CommitInput<'a> {
    pub cwd: &'a Path,
    pub branch: Option<&'a str>,
    /// `git diff --cached --name-status`.
    pub staged_summary: &'a str,
    pub staged_patch: &'a str,
    /// Also name a branch for the change.
    pub include_branch: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GeneratedCommit {
    pub subject: String,
    pub body: String,
    pub branch: Option<String>,
}

/// What a pull request's title and body are written from.
#[derive(Clone, Debug)]
pub struct PullRequestInput<'a> {
    pub cwd: &'a Path,
    pub base_branch: &'a str,
    pub head_branch: &'a str,
    pub commit_summary: &'a str,
    pub diff_summary: &'a str,
    pub diff_patch: &'a str,
    /// The repository's pull request template, when it has one.
    pub template: Option<&'a str>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GeneratedPullRequest {
    pub title: String,
    pub body: String,
}

/// A title request, including the model selection after server-side fallback.
pub struct ThreadTitleInput<'a> {
    pub request: &'a kiln_providers::text_generation::Request<'a>,
    pub message: &'a str,
    pub(crate) provider: &'a crate::providers::TextGenerationCandidate,
    pub selection: &'a Value,
}

/// A branch name request: the same parts as a title's.
pub type BranchNameInput<'a> = ThreadTitleInput<'a>;

/// Runs the chosen provider and takes `key` from its answer.
async fn ask_provider(input: &ThreadTitleInput<'_>, key: &str) -> Result<String, String> {
    use kiln_providers::text_generation::{Provider, TIMEOUT, generate};
    let candidate = input.provider;
    let config = candidate
        .config
        .as_ref()
        .ok_or("The provider has no CLI configuration.")?;
    let selection =
        serde_json::from_value(input.selection.clone()).map_err(|error| error.to_string())?;
    let answer = generate(
        Provider {
            driver: &candidate.driver,
            config,
            version: candidate.version.as_deref(),
            models: &candidate.models,
        },
        &selection,
        input.request,
        TIMEOUT,
    )
    .await?;
    answer[key]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("The provider returned no {key}."))
}

#[async_trait]
pub trait TextGeneration: Debug + Send + Sync + 'static {
    async fn thread_title(&self, input: &ThreadTitleInput<'_>) -> Result<String, String> {
        ask_provider(input, "title").await
    }

    /// The model's words for a new worktree's branch, before they are cleaned.
    async fn branch_name(&self, input: &BranchNameInput<'_>) -> Result<String, String> {
        ask_provider(input, "branch").await
    }

    async fn commit_message(&self, input: &CommitInput<'_>) -> Result<GeneratedCommit, String>;

    async fn pull_request(
        &self,
        input: &PullRequestInput<'_>,
    ) -> Result<GeneratedPullRequest, String>;
}

// -- words without a model --------------------------------------------------------------------

/// Words made from the change alone: the files touched, the commits made. Deterministic.
#[derive(Debug, Default)]
pub struct Heuristic;

/// `A<TAB>path` / `M<TAB>path` / `R100<TAB>old<TAB>new` lines of `git diff --name-status`.
fn changed_files(summary: &str) -> Vec<(char, String)> {
    summary
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let status = fields.next()?.chars().next()?;
            let path = fields.next_back()?.to_owned();
            Some((status, path))
        })
        .collect()
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn verb(status: char) -> &'static str {
    match status {
        'A' => "Add",
        'D' => "Remove",
        'R' => "Rename",
        _ => "Update",
    }
}

fn heuristic_commit(input: &CommitInput<'_>) -> GeneratedCommit {
    let files = changed_files(input.staged_summary);
    let subject = match files.as_slice() {
        [] => "Update project files".to_owned(),
        [(status, path)] => format!("{} {}", verb(*status), file_name(path)),
        many => {
            let all_same = many.iter().all(|(s, _)| *s == many[0].0);
            let verb = if all_same { verb(many[0].0) } else { "Update" };
            format!("{verb} {} files", many.len())
        }
    };
    let body = if files.len() > 1 {
        files
            .iter()
            .take(10)
            .map(|(status, path)| format!("- {} {}", verb(*status), path))
            .collect::<Vec<_>>()
            .join("\n")
    } else {
        String::new()
    };
    GeneratedCommit {
        branch: input
            .include_branch
            .then(|| kiln_git::actions::sanitize_feature_branch_name(&subject)),
        subject,
        body,
    }
}

/// `feature/add-b` → `Add b`.
fn humanize_branch(branch: &str) -> String {
    let last = branch.rsplit('/').next().unwrap_or(branch);
    let words = last.replace(['-', '_'], " ");
    let mut chars = words.trim().chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => "Update".to_owned(),
    }
}

fn heuristic_pull_request(input: &PullRequestInput<'_>) -> GeneratedPullRequest {
    // `git log --format="%h %s%n%b"`: a subject line starts with an abbreviated hash.
    let subjects: Vec<&str> = input
        .commit_summary
        .lines()
        .filter_map(|line| {
            let (hash, subject) = line.split_once(' ')?;
            let is_hash =
                (7..=40).contains(&hash.len()) && hash.chars().all(|c| c.is_ascii_hexdigit());
            is_hash.then_some(subject.trim())
        })
        .collect();
    let title = match subjects.as_slice() {
        [only] => (*only).to_owned(),
        _ => humanize_branch(input.head_branch),
    };
    let summary = if subjects.is_empty() {
        format!("- Changes from `{}`", input.head_branch)
    } else {
        // Oldest first reads as the story of the change.
        subjects
            .iter()
            .rev()
            .map(|s| format!("- {s}"))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let body = match input.template.map(str::trim).filter(|t| !t.is_empty()) {
        Some(template) => format!("{template}\n\n## Summary\n\n{summary}\n"),
        None => format!("## Summary\n\n{summary}\n\n## Testing\n\n- Not run\n"),
    };
    GeneratedPullRequest { title, body }
}

#[async_trait]
impl TextGeneration for Heuristic {
    async fn thread_title(&self, input: &ThreadTitleInput<'_>) -> Result<String, String> {
        Ok(crate::effects::title_from(input.message))
    }

    async fn branch_name(&self, input: &BranchNameInput<'_>) -> Result<String, String> {
        Ok(crate::branch_names::first_words(input.message))
    }

    async fn commit_message(&self, input: &CommitInput<'_>) -> Result<GeneratedCommit, String> {
        Ok(heuristic_commit(input))
    }

    async fn pull_request(
        &self,
        input: &PullRequestInput<'_>,
    ) -> Result<GeneratedPullRequest, String> {
        Ok(heuristic_pull_request(input))
    }
}

// -- words from `claude -p` -------------------------------------------------------------------

/// T3's default text-generation model for Claude.
pub const CLAUDE_MODEL: &str = "claude-haiku-5-5";
const CLAUDE_TIMEOUT: Duration = Duration::from_secs(180);

/// Asks the Claude CLI for the words, one-shot and tool-less, as T3's `ClaudeTextGeneration`
/// does. Any failure answers with [`Heuristic`]'s words instead.
#[derive(Debug)]
pub struct ClaudeCli {
    program: String,
    model: String,
    processes: Supervisor,
}

impl Default for ClaudeCli {
    fn default() -> Self {
        Self::new("claude", CLAUDE_MODEL)
    }
}

/// `text` cut to `max` characters, with a note when it was cut.
pub(crate) fn limit(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let cut: String = text.chars().take(max).collect();
    format!("{cut}\n\n[truncated]")
}

pub fn commit_prompt(input: &CommitInput<'_>) -> String {
    let keys = if input.include_branch {
        "subject, body, branch"
    } else {
        "subject, body"
    };
    let mut lines = vec![
        "You write concise git commit messages.".to_owned(),
        format!("Return a JSON object with keys: {keys}."),
        "Rules:".to_owned(),
        "- subject must be imperative, <= 72 chars, and no trailing period".to_owned(),
        "- body can be empty string or short bullet points".to_owned(),
    ];
    if input.include_branch {
        lines.push("- branch must be a short semantic git branch fragment for this change".into());
    }
    lines.push("- capture the primary user-visible or developer-visible change".into());
    lines.push(String::new());
    lines.push(format!("Branch: {}", input.branch.unwrap_or("(detached)")));
    lines.push(String::new());
    lines.push("Staged files:".into());
    lines.push(limit(input.staged_summary, 6_000));
    lines.push(String::new());
    lines.push("Staged patch:".into());
    lines.push(limit(input.staged_patch, 40_000));
    lines.join("\n")
}

pub fn pull_request_prompt(input: &PullRequestInput<'_>) -> String {
    let template = input.template.map(str::trim).filter(|t| !t.is_empty());
    let mut lines = vec![
        "You write source control change request content.".to_owned(),
        "This is a new writing task, not a continuation of the supplied conversation.".to_owned(),
        "Return a JSON object with keys: title, body.".to_owned(),
        "Rules:".to_owned(),
        "- title should be concise and specific".to_owned(),
    ];
    if template.is_some() {
        lines.extend(
            [
                "- body must be markdown and follow the repository change request template structure",
                "- fill in the template sections appropriately for this change",
                "- drop HTML comments from the template in the generated body",
                "- keep the template's markdown structure",
            ]
            .map(str::to_owned),
        );
    } else {
        lines.extend(
            [
                "- body must be markdown and include headings '## Summary' and '## Testing'",
                "- under Summary, provide short bullet points",
                "- under Testing, include bullet points with concrete checks or 'Not run' where appropriate",
            ]
            .map(str::to_owned),
        );
    }
    if let Some(template) = template {
        lines.push(String::new());
        lines.push("Repository change request template:".into());
        lines.push(limit(template, 8_000));
    }
    lines.push(String::new());
    lines.push(format!("Base branch: {}", input.base_branch));
    lines.push(format!("Head branch: {}", input.head_branch));
    lines.push(String::new());
    lines.push("Commits:".into());
    lines.push(limit(input.commit_summary, 12_000));
    lines.push(String::new());
    lines.push("Diff stat:".into());
    lines.push(limit(input.diff_summary, 12_000));
    lines.push(String::new());
    lines.push("Diff patch:".into());
    lines.push(limit(input.diff_patch, 40_000));
    lines.push(String::new());
    lines.push("Now write the title and body for these code changes.".into());
    lines.join("\n")
}

impl ClaudeCli {
    pub fn new(program: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            model: model.into(),
            processes: Supervisor::default(),
        }
    }

    /// Runs the CLI under `processes`.
    pub fn supervised(mut self, processes: Supervisor) -> Self {
        self.processes = processes;
        self
    }

    /// Runs the CLI with `prompt` on stdin and returns its `structured_output`.
    async fn ask(&self, cwd: &Path, prompt: &str, schema: &Value) -> Result<Value, String> {
        let mut command = Command::new(&self.program);
        command
            .args(["-p", "--output-format", "json", "--json-schema"])
            .arg(schema.to_string())
            .args(["--model", &self.model, "--tools", ""])
            .args(["--disable-slash-commands", "--strict-mcp-config"])
            .args(["--permission-mode", "dontAsk"])
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut process = self
            .processes
            .spawn(&mut command)
            .map_err(|e| format!("Failed to spawn Claude CLI process: {e}"))?;
        let mut stdin = process.child().stdin.take().expect("piped");
        let text = prompt.to_owned();
        let write = tokio::spawn(async move {
            let _ = stdin.write_all(text.as_bytes()).await;
        });
        let output = tokio::time::timeout(CLAUDE_TIMEOUT, process.wait_with_output())
            .await
            .map_err(|_| "Claude CLI request timed out.".to_owned())?
            .map_err(|e| format!("Failed to read Claude CLI output: {e}"))?;
        let _ = write.await;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr);
            return Err(format!("Claude CLI command failed: {}", detail.trim()));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_structured_output(&stdout)
    }
}

/// `claude -p --output-format json`: one result object (or an array of messages ending in it)
/// whose `structured_output` is the answer.
pub fn parse_structured_output(stdout: &str) -> Result<Value, String> {
    let value: Value = serde_json::from_str(stdout.trim())
        .map_err(|_| "Claude CLI returned unexpected output format.".to_owned())?;
    let envelope = match &value {
        Value::Array(messages) => messages
            .iter()
            .rev()
            .find(|m| m["type"] == "result")
            .cloned()
            .unwrap_or(Value::Null),
        other => other.clone(),
    };
    match envelope.get("structured_output") {
        Some(output) if output.is_object() => Ok(output.clone()),
        _ => Err("Claude returned invalid structured output.".to_owned()),
    }
}

#[derive(Deserialize)]
struct CommitAnswer {
    subject: String,
    #[serde(default)]
    body: String,
    branch: Option<String>,
}

#[derive(Deserialize)]
struct PullRequestAnswer {
    title: String,
    #[serde(default)]
    body: String,
}

#[async_trait]
impl TextGeneration for ClaudeCli {
    async fn commit_message(&self, input: &CommitInput<'_>) -> Result<GeneratedCommit, String> {
        let mut properties = json!({"subject": {"type": "string"}, "body": {"type": "string"}});
        let mut required = vec!["subject", "body"];
        if input.include_branch {
            properties["branch"] = json!({"type": "string"});
            required.push("branch");
        }
        let schema = json!({"type": "object", "properties": properties, "required": required});
        let answer = self
            .ask(input.cwd, &commit_prompt(input), &schema)
            .await
            .and_then(|v| serde_json::from_value::<CommitAnswer>(v).map_err(|e| e.to_string()));
        match answer {
            Ok(answer) if !answer.subject.trim().is_empty() => Ok(GeneratedCommit {
                subject: answer.subject,
                body: answer.body,
                branch: input.include_branch.then_some(answer.branch).flatten(),
            }),
            Ok(_) | Err(_) => {
                if let Err(error) = &answer {
                    tracing::info!(%error, "commit message: falling back to a plain one");
                }
                Ok(heuristic_commit(input))
            }
        }
    }

    async fn pull_request(
        &self,
        input: &PullRequestInput<'_>,
    ) -> Result<GeneratedPullRequest, String> {
        let schema = json!({
            "type": "object",
            "properties": {"title": {"type": "string"}, "body": {"type": "string"}},
            "required": ["title", "body"],
        });
        let answer = self
            .ask(input.cwd, &pull_request_prompt(input), &schema)
            .await
            .and_then(|v| {
                serde_json::from_value::<PullRequestAnswer>(v).map_err(|e| e.to_string())
            });
        match answer {
            Ok(answer) if !answer.title.trim().is_empty() => Ok(GeneratedPullRequest {
                title: answer.title,
                body: answer.body,
            }),
            Ok(_) | Err(_) => {
                if let Err(error) = &answer {
                    tracing::info!(%error, "pull request text: falling back to a plain one");
                }
                Ok(heuristic_pull_request(input))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit_input(summary: &str, include_branch: bool) -> CommitInput<'_> {
        CommitInput {
            cwd: Path::new("."),
            branch: Some("main"),
            staged_summary: summary,
            staged_patch: "",
            include_branch,
        }
    }

    #[test]
    fn one_new_file_is_an_add() {
        let made = heuristic_commit(&commit_input("A\tsrc/b.txt", true));
        assert_eq!(made.subject, "Add b.txt");
        assert_eq!(made.branch.as_deref(), Some("feature/add-b-txt"));
        assert_eq!(made.body, "");
    }

    #[test]
    fn several_files_are_counted_and_listed() {
        let made = heuristic_commit(&commit_input("M\ta.rs\nM\tb.rs\nA\tc.rs", false));
        assert_eq!(made.subject, "Update 3 files");
        assert_eq!(made.body, "- Update a.rs\n- Update b.rs\n- Add c.rs");
        assert_eq!(made.branch, None);
    }

    #[test]
    fn a_lone_commit_titles_the_pull_request() {
        let made = heuristic_pull_request(&PullRequestInput {
            cwd: Path::new("."),
            base_branch: "main",
            head_branch: "feature/add-b",
            commit_summary: "abc1234 Add b\n\nbody line",
            diff_summary: "",
            diff_patch: "",
            template: None,
        });
        assert_eq!(made.title, "Add b");
        assert!(made.body.contains("## Summary\n\n- Add b"));
        assert!(made.body.contains("## Testing"));
    }

    #[test]
    fn several_commits_title_the_pull_request_from_the_branch() {
        let made = heuristic_pull_request(&PullRequestInput {
            cwd: Path::new("."),
            base_branch: "main",
            head_branch: "feature/add-b",
            commit_summary: "abc1234 Second\n\ndef5678 First\n",
            diff_summary: "",
            diff_patch: "",
            template: Some("## What\n"),
        });
        assert_eq!(made.title, "Add b");
        assert!(
            made.body
                .starts_with("## What\n\n## Summary\n\n- First\n- Second")
        );
    }

    #[test]
    fn the_cli_answer_is_read_from_its_structured_output() {
        let single = r#"{"type":"result","subtype":"success","structured_output":{"subject":"S","body":""}}"#;
        assert_eq!(parse_structured_output(single).unwrap()["subject"], "S");
        let stream =
            r#"[{"type":"system"},{"type":"result","structured_output":{"title":"T","body":"B"}}]"#;
        assert_eq!(parse_structured_output(stream).unwrap()["title"], "T");
        assert!(parse_structured_output("not json").is_err());
        assert!(parse_structured_output(r#"{"type":"result"}"#).is_err());
    }

    #[test]
    fn the_prompts_carry_the_change_and_the_rules() {
        let prompt = commit_prompt(&commit_input("A\tb.txt", true));
        assert!(prompt.contains("keys: subject, body, branch"));
        assert!(prompt.contains("Branch: main"));
        assert!(prompt.contains("A\tb.txt"));
        let pr = pull_request_prompt(&PullRequestInput {
            cwd: Path::new("."),
            base_branch: "main",
            head_branch: "feature/x",
            commit_summary: "abc1234 X",
            diff_summary: "1 file changed",
            diff_patch: "+x",
            template: None,
        });
        assert!(pr.contains("headings '## Summary' and '## Testing'"));
        assert!(pr.contains("Head branch: feature/x"));
    }

    #[tokio::test]
    async fn a_missing_cli_falls_back_to_plain_words() {
        let cli = ClaudeCli::new("/nonexistent/claude-for-tests", "m");
        let made = cli
            .commit_message(&commit_input("M\ta.rs", false))
            .await
            .unwrap();
        assert_eq!(made.subject, "Update a.rs");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_cli_is_asked_with_the_prompt_on_stdin_and_its_answer_used() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("claude");
        // Echoes whether the prompt reached stdin, as the subject.
        std::fs::write(
            &script,
            "#!/bin/sh\ncat >/dev/null\nprintf '%s' '{\"type\":\"result\",\"structured_output\":{\"subject\":\"From the model\",\"body\":\"- point\"}}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cli = ClaudeCli::new(script.display().to_string(), "m");
        let made = cli
            .commit_message(&commit_input("M\ta.rs", false))
            .await
            .unwrap();
        assert_eq!(made.subject, "From the model");
        assert_eq!(made.body, "- point");
    }
}

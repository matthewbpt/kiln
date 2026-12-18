//! Pull requests an agent opened from a shell (`changeRequestsCreatedBy`,
//! `PullRequestSyncReactor.ts`): an agent that runs `gh pr create` gets the new pull request
//! linked as if it had called `link_pull_request`.
//!
//! Only a command that *runs* `gh pr create` counts; the words in `echo "gh pr create"` or a
//! heredoc do not. A URL on a line of its own in the output is the new pull request, unless the
//! command also names its number (`gh pr view 12` prints a pull request that already existed), or
//! the command lists pull requests, which makes any URL in the output untrustworthy.

use kiln_protocol::orchestration::{PullRequestKey, parse_pull_request_url};

/// A pull request a command opened.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreatedPullRequest {
    pub key: PullRequestKey,
    pub url: String,
}

/// Codex runs each command as `/bin/zsh -lc '<script>'`: the script inside the quotes.
fn unwrap_shell(input: &str) -> String {
    let trimmed = input.trim_start();
    let mut words = trimmed.splitn(3, char::is_whitespace);
    let (Some(shell), Some(flag), Some(rest)) = (words.next(), words.next(), words.next()) else {
        return input.to_owned();
    };
    let shell = shell.rsplit('/').next().unwrap_or(shell);
    if !matches!(shell, "sh" | "bash" | "zsh" | "dash" | "ksh") || !matches!(flag, "-c" | "-lc") {
        return input.to_owned();
    }
    let rest = rest.trim();
    let mut chars = rest.chars();
    match chars.next() {
        Some(quote @ ('\'' | '"')) if rest.ends_with(quote) && rest.len() > 1 => {
            let inner = &rest[1..rest.len() - 1];
            if quote == '\'' {
                inner.replace("'\\''", "'")
            } else {
                inner.replace("\\\"", "\"").replace("\\\\", "\\")
            }
        }
        _ => rest.to_owned(),
    }
}

/// The commands a script runs: split at `;`, `&&`, `||`, `|` and newlines outside quotes, with
/// quoted text and heredoc bodies left in (they are arguments, not commands).
fn segments(script: &str) -> Vec<String> {
    let mut result = vec![];
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut heredoc: Option<String> = None;
    let mut chars = script.chars().peekable();
    let mut line = String::new();
    while let Some(c) = chars.next() {
        if let Some(tag) = &heredoc {
            // Inside a heredoc body: lines until the tag are text.
            if c == '\n' {
                if line.trim() == tag {
                    heredoc = None;
                }
                line.clear();
            } else {
                line.push(c);
            }
            current.push(c);
            continue;
        }
        if let Some(q) = quote {
            current.push(c);
            if c == '\\' && q == '"' {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            } else if c == q {
                quote = None;
            }
            continue;
        }
        match c {
            '\'' | '"' => {
                quote = Some(c);
                current.push(c);
            }
            '\\' => {
                current.push(c);
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            '<' if chars.peek() == Some(&'<') => {
                chars.next();
                current.push_str("<<");
                // `<<'EOF'`, `<<-EOF`, `<<EOF`: read the tag.
                let mut tag = String::new();
                while chars
                    .peek()
                    .is_some_and(|c| c.is_whitespace() && *c != '\n')
                {
                    chars.next();
                }
                if chars.peek() == Some(&'-') {
                    chars.next();
                }
                let opener = chars.peek().copied().filter(|c| *c == '\'' || *c == '"');
                if opener.is_some() {
                    chars.next();
                }
                while let Some(&next) = chars.peek() {
                    if next.is_alphanumeric() || next == '_' {
                        tag.push(next);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if opener.is_some() {
                    chars.next();
                }
                if !tag.is_empty() {
                    heredoc = Some(tag);
                    line.clear();
                    // The rest of this line still runs; the body starts at the next one.
                    for next in chars.by_ref() {
                        current.push(next);
                        if next == '\n' {
                            break;
                        }
                    }
                }
            }
            ';' | '\n' | '|' => {
                if c == '|' && chars.peek() == Some(&'|') {
                    chars.next();
                }
                result.push(std::mem::take(&mut current));
            }
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                result.push(std::mem::take(&mut current));
            }
            _ => current.push(c),
        }
    }
    result.push(current);
    result
}

/// The command a segment starts, past `NAME=value` assignments and wrappers like `timeout 60`.
fn command_of(segment: &str) -> String {
    let mut rest = segment.trim_start();
    loop {
        let word_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let word = &rest[..word_end];
        let is_assignment = word.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty() && name.chars().all(|c| c.is_alphanumeric() || c == '_')
        });
        if is_assignment || matches!(word, "env" | "time" | "nohup" | "command" | "exec") {
            rest = rest[word_end..].trim_start();
        } else if word == "timeout" {
            let after = rest[word_end..].trim_start();
            let arg_end = after.find(char::is_whitespace).unwrap_or(after.len());
            rest = after[arg_end..].trim_start();
        } else {
            return rest.to_owned();
        }
    }
}

fn starts_with_words(command: &str, words: &[&str]) -> bool {
    let mut parts = command.split_whitespace();
    words.iter().all(|word| parts.next() == Some(*word))
}

fn is_create(command: &str) -> bool {
    starts_with_words(command, &["gh", "pr", "create"])
}

fn lists_pull_requests(command: &str) -> bool {
    starts_with_words(command, &["gh", "pr", "list"])
        || starts_with_words(command, &["gh", "pr", "status"])
        || starts_with_words(command, &["gh", "search", "prs"])
        || starts_with_words(command, &["gh", "api"])
}

/// Whether `number` appears in `text` as a whole word, as in `gh pr view 12` or `.../pull/12`.
fn names_number(text: &str, number: u64) -> bool {
    let digits = number.to_string();
    text.match_indices(&digits).any(|(at, _)| {
        let before = text[..at].chars().next_back();
        let after = text[at + digits.len()..].chars().next();
        !before.is_some_and(|c| c.is_ascii_digit()) && !after.is_some_and(|c| c.is_ascii_digit())
    })
}

/// The pull requests `input` (a shell command) opened, from its `output`.
pub fn pull_requests_created_by(input: &str, output: &str) -> Vec<CreatedPullRequest> {
    if !input.contains("gh") {
        return vec![];
    }
    let script = unwrap_shell(input);
    let parts = segments(&script);
    let commands: Vec<String> = parts.iter().map(|part| command_of(part)).collect();
    let creates = commands.iter().filter(|c| is_create(c)).count();
    if creates == 0 || commands.iter().any(|c| lists_pull_requests(c)) {
        return vec![];
    }
    // Everything the other commands say, quoted text included.
    let others: String = parts
        .iter()
        .zip(&commands)
        .filter(|(_, command)| !is_create(command))
        .map(|(part, _)| part.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let mut created: Vec<CreatedPullRequest> = vec![];
    for line in output.lines() {
        let line = line.trim();
        if line.contains(char::is_whitespace) || !line.starts_with("http") {
            continue;
        }
        let Some(key) = parse_pull_request_url(line) else {
            continue;
        };
        if names_number(&others, key.number) || created.iter().any(|c| c.key == key) {
            continue;
        }
        created.push(CreatedPullRequest {
            key,
            url: line.to_owned(),
        });
    }
    // More URLs than create commands means something else printed some.
    if created.len() > creates {
        return vec![];
    }
    created
}

/// Which pull requests a merge or close command ends (`changeRequestsClosedBy`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Closes {
    /// A bare `gh pr merge` ends the checked-out branch's, whichever that is.
    Any,
    Numbers(Vec<u64>),
}

impl Closes {
    pub fn covers(&self, number: u64) -> bool {
        match self {
            Closes::Any => true,
            Closes::Numbers(numbers) => numbers.contains(&number),
        }
    }
}

/// A command's words with shell quotes taken off; a quoted phrase stays one word.
fn words(command: &str) -> Vec<String> {
    let mut words = vec![];
    let mut current: Option<String> = None;
    let mut quote: Option<char> = None;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                if let Some(next) = chars.next() {
                    current.get_or_insert_default().push(next);
                }
            }
            (Some(_), c) => current.get_or_insert_default().push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                current.get_or_insert_default();
            }
            (None, c) if c.is_whitespace() => words.extend(current.take()),
            (None, '\\') => {
                if let Some(next) = chars.next() {
                    current.get_or_insert_default().push(next);
                }
            }
            (None, c) => current.get_or_insert_default().push(c),
        }
    }
    words.extend(current);
    words
}

/// The pull request a word names: `12`, `#12`, or a pull request URL.
fn named_number(word: &str) -> Option<u64> {
    let digits = word.strip_prefix('#').unwrap_or(word);
    if !digits.is_empty() && digits.chars().all(|c| c.is_ascii_digit()) {
        return digits.parse().ok();
    }
    if word.starts_with('-') {
        return None;
    }
    let path = word.trim_end_matches('/');
    let (_, tail) = path
        .rsplit_once("/pull/")
        .or_else(|| path.rsplit_once("/pulls/"))?;
    tail.parse().ok()
}

/// Whether `input` (a shell command) merges or closes pull requests, and which
/// (`isChangeRequestCloseCommand`, `changeRequestsClosedBy`). `None` when it does neither.
pub fn pull_requests_closed_by(input: &str) -> Option<Closes> {
    if !input.contains("gh") {
        return None;
    }
    let script = unwrap_shell(input);
    let mut named = vec![];
    let mut any = false;
    for part in segments(&script) {
        let command = command_of(&part);
        if !starts_with_words(&command, &["gh", "pr", "merge"])
            && !starts_with_words(&command, &["gh", "pr", "close"])
        {
            continue;
        }
        // Each merge and close takes one pull request, so a later one is option text.
        let mut target = None;
        for word in words(&command).iter().skip(3) {
            // A comment ends the command.
            if word.starts_with('#') && named_number(word).is_none() {
                break;
            }
            if let Some(number) = named_number(word) {
                target = Some(number);
                break;
            }
        }
        match target {
            Some(number) => named.push(number),
            None => any = true,
        }
    }
    if any {
        Some(Closes::Any)
    } else if named.is_empty() {
        None
    } else {
        Some(Closes::Numbers(named))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn merges_and_closes_name_their_pull_requests() {
        use super::{Closes, pull_requests_closed_by as closed};
        assert_eq!(
            closed("gh pr merge 19 --squash"),
            Some(Closes::Numbers(vec![19]))
        );
        assert_eq!(closed("gh pr close #7"), Some(Closes::Numbers(vec![7])));
        assert_eq!(
            closed("gh pr merge https://github.com/acme/app/pull/12 --auto"),
            Some(Closes::Numbers(vec![12]))
        );
        assert_eq!(closed("gh pr merge --squash"), Some(Closes::Any));
        assert_eq!(
            closed("/bin/zsh -lc 'gh pr merge 19 --subject \"Release 20\"'"),
            Some(Closes::Numbers(vec![19]))
        );
        assert_eq!(
            closed("gh pr merge --subject \"Release 20\""),
            Some(Closes::Any),
            "a number inside option text names nothing"
        );
        assert_eq!(
            closed("git push && gh pr merge 3 && gh pr close 4"),
            Some(Closes::Numbers(vec![3, 4]))
        );
        assert_eq!(closed("gh pr view 19"), None);
        assert_eq!(closed("echo 'gh pr merge 19'"), None);
        assert!(Closes::Any.covers(5));
        assert!(!Closes::Numbers(vec![3]).covers(5));
    }

    use super::*;

    const URL: &str = "https://github.com/acme/app/pull/12";

    fn created(input: &str, output: &str) -> Vec<u64> {
        pull_requests_created_by(input, output)
            .into_iter()
            .map(|c| c.key.number)
            .collect()
    }

    #[test]
    fn a_create_command_whose_output_ends_in_a_url_opened_that_pull_request() {
        let output = format!("Creating pull request for feature into main in acme/app\n\n{URL}\n");
        assert_eq!(created("gh pr create --title x --body y", &output), [12]);
        assert_eq!(
            created(
                "cd app && git push -u origin HEAD && gh pr create --fill",
                &output
            ),
            [12]
        );
        assert_eq!(
            created("GH_TOKEN=x timeout 60 gh pr create --fill", &output),
            [12]
        );
    }

    #[test]
    fn codex_wraps_commands_in_a_login_shell() {
        let output = format!("{URL}\n");
        assert_eq!(
            created(
                r#"/bin/zsh -lc 'git push && gh pr create --title "it'\''s" --fill'"#,
                &output
            ),
            [12]
        );
    }

    #[test]
    fn the_words_gh_pr_create_are_not_a_command() {
        let output = format!("{URL}\n");
        assert_eq!(
            created(r#"echo "run gh pr create later""#, &output),
            Vec::<u64>::new()
        );
        assert_eq!(
            created("cat <<'EOF'\ngh pr create\nEOF", &output),
            Vec::<u64>::new(),
            "heredoc bodies are text"
        );
        assert_eq!(created("gh pr view 12", &output), Vec::<u64>::new());
    }

    #[test]
    fn a_pull_request_the_command_names_already_existed() {
        let output = format!("{URL}\n");
        assert_eq!(
            created("gh pr create --fill; gh pr view 12 --web", &output),
            Vec::<u64>::new()
        );
        // 112 is not 12.
        assert_eq!(
            created("gh pr create --fill; gh pr view 112", &output),
            [12]
        );
    }

    #[test]
    fn listing_commands_make_the_output_untrustworthy() {
        let output = format!("{URL}\nhttps://github.com/acme/app/pull/13\n");
        assert_eq!(
            created("gh pr create --fill && gh pr list", &output),
            Vec::<u64>::new()
        );
        // More URLs than create commands.
        assert_eq!(created("gh pr create --fill", &output), Vec::<u64>::new());
    }

    #[test]
    fn two_creates_can_print_two_urls() {
        let output = format!("{URL}\nhttps://github.com/acme/app/pull/13\n");
        assert_eq!(
            created("gh pr create --base a; gh pr create --base b", &output),
            [12, 13]
        );
    }

    #[test]
    fn lines_that_only_mention_a_url_are_not_a_pull_request() {
        let output = format!("see {URL} for details\n");
        assert_eq!(created("gh pr create --fill", &output), Vec::<u64>::new());
    }
}

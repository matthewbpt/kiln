//! Which failing checks and comments the wakes of [`watch_message`](super::watch_message) and
//! [`combine_wakes`](super::combine_wakes) name. A wake's text is the only record of that: the
//! notification beside it doesn't list them.

use std::collections::HashSet;

use super::Check;
use super::message::{
    CHECKS_FAILED, CHECKS_FINISHED, ITEM, failed_check_line, on_commit, remarks_heading,
    update_header, url_suffix,
};

/// The items that wakes have named, each as the line that names it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Told {
    checks: HashSet<ToldCheck>,
    comments: HashSet<ToldComment>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ToldCheck {
    /// The first line about its pull request.
    header: String,
    /// ` on abc1234`.
    commit: String,
    line: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ToldComment {
    header: String,
    line: String,
}

/// The list a line of a wake belongs to.
enum List<'a> {
    FailedChecks { commit: &'a str },
    Comments,
}

impl<'a> List<'a> {
    /// The list this line begins, if it is one of items to fix.
    fn begun_by(line: &'a str) -> Option<Self> {
        let commit = if let Some(rest) = line.strip_prefix(CHECKS_FAILED) {
            rest.strip_suffix(':')
        } else if let Some(rest) = line.strip_prefix(CHECKS_FINISHED) {
            rest.split_once(':').map(|(commit, _)| commit)
        } else {
            let count = line.strip_prefix("- ")?.split(' ').next()?.parse().ok()?;
            return (line == remarks_heading(count)).then_some(Self::Comments);
        };
        commit.map(|commit| Self::FailedChecks { commit })
    }
}

impl Told {
    pub fn in_wakes<'a>(texts: impl IntoIterator<Item = &'a str>) -> Self {
        let mut told = Told::default();
        for text in texts {
            // Each pull request of a combined wake has a paragraph of its own.
            for paragraph in text.split("\n\n") {
                told.read(paragraph);
            }
        }
        told
    }

    fn read(&mut self, paragraph: &str) {
        let mut lines = paragraph.split('\n');
        // Kept whatever it says: only the header of an update is ever asked for.
        let header = lines.next().unwrap_or_default();
        let mut list = None;
        for line in lines {
            if !line.starts_with(ITEM) {
                list = List::begun_by(line);
                continue;
            }
            let (header, line) = (header.to_owned(), line.to_owned());
            match list {
                Some(List::FailedChecks { commit }) => {
                    self.checks.insert(ToldCheck {
                        header,
                        commit: commit.to_owned(),
                        line,
                    });
                }
                Some(List::Comments) => {
                    self.comments.insert(ToldComment { header, line });
                }
                None => {}
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.checks.is_empty() && self.comments.is_empty()
    }

    /// Whether a wake named this failing check of the pull request, on its commit `head_sha`.
    /// `url` is the one the pull request is linked with.
    pub fn of_check(&self, number: u64, url: &str, head_sha: Option<&str>, check: &Check) -> bool {
        let Some(head_sha) = head_sha.filter(|sha| !sha.is_empty()) else {
            return false;
        };
        let header = update_header(number, url);
        let commit = on_commit(Some(head_sha));
        let named = |name: &str| {
            let name = name.to_owned();
            self.checks.contains(&ToldCheck {
                header: header.clone(),
                commit: commit.clone(),
                line: failed_check_line(&Check {
                    name,
                    ..check.clone()
                }),
            })
        };
        if named(&check.name) {
            return true;
        }
        // `pullRequests.detail` puts the workflow first (`CI / build`) when two have a job of the
        // same name, and Kiln's watch doesn't. The page then says that it is the same job.
        !url_suffix(&check.url).is_empty()
            && check
                .name
                .match_indices(" / ")
                .any(|(at, separator)| named(&check.name[at + separator.len()..]))
    }

    /// Whether a wake named the comment or review with this `comment_url`.
    pub fn of_comment(&self, number: u64, url: &str, comment_url: &str) -> bool {
        if comment_url.is_empty() {
            return false;
        }
        let header = update_header(number, url);
        let ending = format!(" {comment_url}");
        self.comments
            .iter()
            .any(|told| told.header == header && told.line.ends_with(&ending))
    }
}

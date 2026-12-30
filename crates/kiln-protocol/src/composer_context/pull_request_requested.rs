//! Which findings of a pull request a message asks to have fixed: the reading side of
//! [`pull_request_fix`](super::pull_request_fix), for one finding and for all of them
//! (`buildFixFindingHandoff`, `buildFixFindingsHandoff`), whether Kiln or T3 wrote the request.
//!
//! A review thread is attached to the message. A check or a review is only quoted on a line of
//! its own, so it is found by that line, under the sentence that asks for it.

use std::collections::HashSet;

use super::pull_request_fix::{
    FIX_CHECK, FIX_REVIEW, bounded_field, pull_request_context_id, quoted_check, quoted_review,
    thread_context_id,
};
use super::{Excerpt, collect_references};
use crate::pull_request::PullRequestComment;

/// Where the request for all findings lists the checks.
const FAILING_CHECKS: &str = "Failing checks:";
/// Where it lists the reviews.
const REVIEW_REMARKS: &str = "Review remarks with no line to attach them to:";

/// Which pull request a finding is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PullRequestName<'a> {
    pub number: u64,
    pub url: &'a str,
    /// The thread has no other, so a request that names none is about this one.
    pub only_one: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Quoted {
    Check,
    Review,
}

/// One quoted finding.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Quote {
    kind: Quoted,
    /// How the request for all findings begins, which names the pull request.
    all_of: Option<String>,
    text: String,
}

/// The findings a message asks for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestedFixes {
    quotes: Vec<Quote>,
    /// The ids of what is attached and linked.
    attached: HashSet<String>,
    /// Whether any of it is a pull request.
    names_one: bool,
}

impl RequestedFixes {
    /// Reads a message: its text, and what is attached to it.
    pub fn of(text: &str, attached: &[Excerpt]) -> Self {
        let linked: HashSet<String> = collect_references(text)
            .into_iter()
            .map(|link| link.context_id)
            .collect();
        let attached: Vec<&Excerpt> = attached
            .iter()
            .filter(|excerpt| linked.contains(excerpt.context_id()))
            .collect();
        RequestedFixes {
            quotes: quotes(text),
            names_one: attached.iter().any(
                |excerpt| matches!(excerpt, Excerpt::Review(record) if record.pull_request.is_some()),
            ),
            attached: attached
                .iter()
                .map(|excerpt| excerpt.context_id().to_owned())
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.quotes.is_empty() && self.attached.is_empty()
    }

    pub fn holds_check(
        &self,
        on: &PullRequestName<'_>,
        name: &str,
        description: Option<&str>,
    ) -> bool {
        let exact = quoted_check(name, description);
        // Only commit statuses have a description, and it can change while the check stays the
        // same one: "Failing after 3m".
        let named = description.map(|_| format!("{}: ", bounded_field(name)));
        self.quotes_on(on, Quoted::Check).any(|quote| {
            quote == exact || named.as_ref().is_some_and(|named| quote.starts_with(named))
        })
    }

    pub fn holds_review(&self, on: &PullRequestName<'_>, review: &PullRequestComment) -> bool {
        let line = quoted_review(review);
        self.quotes_on(on, Quoted::Review)
            .any(|quote| quote == line)
    }

    /// `thread`: a review thread's id, which is its own on the whole host.
    pub fn holds_thread(&self, thread: &str) -> bool {
        self.attached.contains(&thread_context_id(thread))
    }

    fn quotes_on(&self, on: &PullRequestName<'_>, kind: Quoted) -> impl Iterator<Item = &str> {
        let attached = if self.names_one {
            self.attached.contains(&pull_request_context_id(on.url))
        } else {
            on.only_one
        };
        // `Fix the actionable findings on PR #42, titled …, at …`: the title is anyone's, but
        // nothing follows the URL.
        let begins = format!("#{}, titled `", on.number);
        let ends = format!("`, at `{}`.", bounded_field(on.url));
        self.quotes
            .iter()
            .filter(move |quote| quote.kind == kind)
            .filter(move |quote| match &quote.all_of {
                Some(named) => named.starts_with(&begins) && named.ends_with(&ends),
                None => attached,
            })
            .map(|quote| quote.text.as_str())
    }
}

/// The findings quoted in `text`.
fn quotes(text: &str) -> Vec<Quote> {
    let mut quotes = Vec::new();
    // The request being read, if it is for all findings, and what its next quotes are.
    let mut all_of: Option<String> = None;
    let mut next: Option<Quoted> = None;
    for line in text.lines().map(str::trim_end) {
        if line == FIX_CHECK || line == FIX_REVIEW {
            all_of = None;
            next = Some(if line == FIX_CHECK {
                Quoted::Check
            } else {
                Quoted::Review
            });
        } else if let Some(named) = all_findings_on(line) {
            all_of = Some(named.to_owned());
            next = None;
        } else if line.is_empty() {
            all_of = None;
            next = None;
        } else if let Some(quote) = line.strip_prefix("> ") {
            let Some(kind) = next else { continue };
            quotes.extend(without_links(quote).into_iter().map(|text| Quote {
                kind,
                all_of: all_of.clone(),
                text,
            }));
            if all_of.is_none() {
                next = None;
            }
        } else if all_of.is_some() {
            next = match line {
                FAILING_CHECKS => Some(Quoted::Check),
                REVIEW_REMARKS => Some(Quoted::Review),
                _ => None,
            };
        }
    }
    quotes
}

/// The rest of the line that begins the request for all findings, from the number on. T3 calls
/// it "PR" or "MR", as its host does.
fn all_findings_on(line: &str) -> Option<&str> {
    let (term, rest) = line
        .strip_prefix("Fix the actionable findings on ")?
        .split_once(' ')?;
    (!term.is_empty() && rest.starts_with('#')).then_some(rest)
}

/// What a quote can have been before links were added to its end, and the user's words after them.
fn without_links(quote: &str) -> Vec<String> {
    let mut readings = vec![quote.to_owned()];
    if let Some(link) = collect_references(quote).first() {
        readings.push(quote[..link.start].trim_end().to_owned());
    }
    readings
}

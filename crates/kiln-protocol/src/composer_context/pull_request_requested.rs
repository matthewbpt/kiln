//! Which findings of a pull request a message asks to have fixed: the reading side of
//! [`pull_request_fix`](super::pull_request_fix), for one finding and for all of them
//! (`buildFixFindingHandoff`, `buildFixFindingsHandoff`), whether Kiln or T3 wrote the request.
//!
//! A review thread is attached to the message. A check or a review is only quoted on a line of
//! its own, so it is found by that line, under the sentence that asks for it.

use std::collections::{HashMap, HashSet};

use super::pull_request_fix::{
    FAILING_CHECKS, FIX_ALL_ON, FIX_CHECK, FIX_REVIEW, Handoff, REVIEW_REMARKS, bounded_field,
    check_line, pull_request_context_id, review_line, thread_context_id,
};
use super::{Excerpt, collect_references};
use crate::pull_request::PullRequestComment;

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
    /// What it can have been before links were added to its end: the line as it is, then the line
    /// up to its first link.
    readings: Vec<String>,
}

impl Quote {
    /// The finding alone, without the links after it.
    fn finding(&self) -> &str {
        self.readings.last().map_or("", String::as_str)
    }

    fn is_same(&self, other: &Quote) -> bool {
        (self.kind, &self.all_of, self.finding()) == (other.kind, &other.all_of, other.finding())
    }
}

/// Which pull request each single finding in a message was asked for on. T3's request for one
/// doesn't say, and a message can attach several pull requests.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FindingOrigins(Vec<Origin>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Origin {
    quote: Quote,
    /// The id of the pull request's attachment.
    pull_request: String,
}

impl FindingOrigins {
    /// Notes that this request was added.
    pub fn note(&mut self, request: &Handoff) {
        let mut attached = request.attachments.iter();
        let Some(pull_request) = attached.find(|record| record.pull_request.is_some()) else {
            return;
        };
        for quote in quotes(&request.prompt) {
            let origin = Origin {
                quote,
                pull_request: pull_request.context_id.clone(),
            };
            if origin.quote.all_of.is_none() && !self.0.contains(&origin) {
                self.0.push(origin);
            }
        }
    }

    /// Forgets the findings `text` no longer quotes, and those whose pull request it no longer
    /// links.
    pub fn keep_those_in(&mut self, text: &str) {
        if self.0.is_empty() {
            return;
        }
        let quotes = quotes(text);
        let links = collect_references(text);
        self.0.retain(|origin| {
            quotes.iter().any(|quote| quote.is_same(&origin.quote))
                && links
                    .iter()
                    .any(|link| link.context_id == origin.pull_request)
        });
    }

    /// Whether this quote can be about that pull request. One whose origin isn't known, because
    /// T3 wrote it, can be about any.
    fn allow(&self, quote: &Quote, pull_request: &str) -> bool {
        let mut known = self.0.iter().filter(|o| o.quote.is_same(quote)).peekable();
        known.peek().is_none() || known.any(|origin| origin.pull_request == pull_request)
    }
}

/// The findings a message asks for.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestedFixes {
    quotes: Vec<Quote>,
    origins: FindingOrigins,
    /// What is attached and linked, by id.
    attached: HashMap<String, Excerpt>,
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
            origins: FindingOrigins::default(),
            names_one: attached.iter().any(|excerpt| is_pull_request(excerpt)),
            attached: attached
                .into_iter()
                .map(|excerpt| (excerpt.context_id().to_owned(), excerpt.clone()))
                .collect(),
        }
    }

    /// The same, knowing where its findings came from.
    pub fn asked_on(self, origins: &FindingOrigins) -> Self {
        RequestedFixes {
            origins: origins.clone(),
            ..self
        }
    }

    /// Leaves only the findings that `later`, the same message after an edit, still asks for. A
    /// review thread attached anew, with what was said since, is not one of them.
    pub fn keep_those_in(&mut self, later: &RequestedFixes) {
        self.quotes
            .retain(|quote| later.quotes.iter().any(|other| other.is_same(quote)));
        self.attached.retain(|id, excerpt| {
            let other = later.attached.get(id);
            other.is_some_and(|other| other == excerpt || is_pull_request(other))
        });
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
        let exact = check_line(name, description);
        // Only commit statuses have a description, and it can change while the check stays the
        // same one: "Failing after 3m".
        let named = description.map(|_| format!("{}: ", bounded_field(name)));
        self.quotes_on(on, Quoted::Check).any(|quote| {
            quote == exact || named.as_ref().is_some_and(|named| quote.starts_with(named))
        })
    }

    pub fn holds_review(&self, on: &PullRequestName<'_>, review: &PullRequestComment) -> bool {
        let line = review_line(review);
        self.quotes_on(on, Quoted::Review)
            .any(|quote| quote == line)
    }

    /// `thread`: a review thread's id, which is its own on the whole host.
    pub fn holds_thread(&self, thread: &str) -> bool {
        self.attached.contains_key(&thread_context_id(thread))
    }

    fn quotes_on(&self, on: &PullRequestName<'_>, kind: Quoted) -> impl Iterator<Item = &str> {
        let id = pull_request_context_id(on.url);
        let attached = if self.names_one {
            self.attached.contains_key(&id)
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
                None => attached && self.origins.allow(quote, &id),
            })
            .flat_map(|quote| quote.readings.iter().map(String::as_str))
    }
}

fn is_pull_request(excerpt: &Excerpt) -> bool {
    matches!(excerpt, Excerpt::Review(record) if record.pull_request.is_some())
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
            quotes.push(Quote {
                kind,
                all_of: all_of.clone(),
                readings: without_links(quote),
            });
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
        .strip_prefix(FIX_ALL_ON)?
        .strip_prefix(' ')?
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

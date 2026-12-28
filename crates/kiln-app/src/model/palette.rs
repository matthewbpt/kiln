//! Command palette: what can be run or opened, and fuzzy ranking of it against a query.

use super::{EnvironmentId, ProjectId, ThreadId};

/// Something the palette can do on its own (no argument).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteAction {
    NewThread,
    ToggleTerminal,
    /// Switch a Terminal thread between its CLI and the recorded conversation.
    ToggleConversation,
    OpenEditor,
    ToggleDiff,
    ToggleFiles,
    AddProject,
    AddEnvironment,
    /// The import wizard (IMP1).
    ImportFromT3,
    ArchiveThread,
    UnarchiveThread,
    RenameThread,
    /// Settle the open thread, or bring it back from Settled (T3's `thread.settle`).
    ToggleSettled,
    ToggleArchived,
    SwitchTheme,
    OpenSettings,
    OpenScheduledTasks,
    OpenUsage,
    /// Only for a server that an app started.
    QuitAndStopServer,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteTarget {
    Action(PaletteAction),
    /// Switch to a workspace, or to All projects.
    Workspace(Option<String>),
    /// Open a thread.
    Thread(ThreadId),
    /// Start a thread in a project.
    NewThreadIn(ProjectId),
    /// Start a thread with no project, on an environment.
    NewThreadWithoutProject(EnvironmentId),
    /// Add a project on a specific environment (offered per environment when several are connected).
    AddProjectIn(EnvironmentId),
    /// Open a thread at the message a search found.
    Message(Box<super::search::MessageRow>),
    File {
        path: String,
        request_id: u64,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteGroup {
    Action,
    Thread,
    Project,
    /// Threads whose messages match.
    Message,
    File,
}

impl PaletteGroup {
    pub fn label(self) -> &'static str {
        match self {
            Self::Action => "Actions",
            Self::Thread => "Threads",
            Self::Project => "Projects",
            Self::Message => "In messages",
            Self::File => "Files",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteItem {
    pub group: PaletteGroup,
    pub title: String,
    /// Dimmer text after the title (project / environment).
    pub subtitle: String,
    /// The key that runs this row, shown at its right edge (⌘1, ⌥⌘N).
    pub hint: String,
    pub target: PaletteTarget,
}

impl PaletteItem {
    pub fn action(action: PaletteAction, title: &str, subtitle: &str) -> Self {
        Self {
            group: PaletteGroup::Action,
            title: title.to_owned(),
            subtitle: subtitle.to_owned(),
            hint: String::new(),
            target: PaletteTarget::Action(action),
        }
    }
}

/// A scored match: the item's index in the searched list and the title positions that matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ranked {
    pub index: usize,
    pub score: i32,
    /// Char indices into the title (empty when only the subtitle matched).
    pub title_matches: Vec<usize>,
}

fn is_boundary(prev: Option<char>, c: char) -> bool {
    match prev {
        None => true,
        Some(p) => !p.is_alphanumeric() || (p.is_lowercase() && c.is_uppercase()),
    }
}

/// Subsequence match of `query` in `text` with a score (higher is better), or `None`.
///
/// Rewards a match at the start, at word boundaries and in runs; penalizes gaps and late starts.
pub fn fuzzy_match(query: &str, text: &str) -> Option<(i32, Vec<usize>)> {
    let q: Vec<char> = query
        .chars()
        .filter(|c| !c.is_whitespace())
        .flat_map(char::to_lowercase)
        .collect();
    if q.is_empty() {
        return Some((0, Vec::new()));
    }
    let t: Vec<char> = text.chars().collect();
    let lower: Vec<char> = t
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();

    // Prefer the best of: a contiguous substring (earliest), else greedy-from-boundaries.
    let mut best: Option<(i32, Vec<usize>)> = None;
    let mut consider = |matches: Vec<usize>| {
        let mut score = 0;
        let mut prev: Option<usize> = None;
        for &ix in &matches {
            score += 10;
            if is_boundary(ix.checked_sub(1).map(|p| t[p]), t[ix]) {
                score += 12;
            }
            match prev {
                Some(p) if ix == p + 1 => score += 15,
                Some(p) => score -= (ix - p - 1).min(8) as i32,
                None => score -= (ix.min(12)) as i32,
            }
            prev = Some(ix);
        }
        if matches.first() == Some(&0) {
            score += 20;
        }
        if matches.len() == t.len() {
            score += 30;
        }
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, matches));
        }
    };

    // Every start position where the first query char matches: greedy forward from there.
    for start in 0..lower.len() {
        if lower[start] != q[0] {
            continue;
        }
        let mut matches = vec![start];
        let mut at = start + 1;
        for &qc in &q[1..] {
            match (at..lower.len()).find(|&i| lower[i] == qc) {
                Some(i) => {
                    matches.push(i);
                    at = i + 1;
                }
                None => {
                    matches.clear();
                    break;
                }
            }
        }
        if !matches.is_empty() {
            consider(matches);
        }
    }
    best
}

/// Items matching `query`, best first (ties keep the input order). An empty query keeps
/// everything in order. A subtitle-only match ranks below any title match.
pub fn search(items: &[PaletteItem], query: &str) -> Vec<Ranked> {
    if query.trim().is_empty() {
        return (0..items.len())
            .map(|index| Ranked {
                index,
                score: 0,
                title_matches: Vec::new(),
            })
            .collect();
    }
    let mut out: Vec<Ranked> = items
        .iter()
        .enumerate()
        .filter_map(|(index, item)| {
            if let Some((score, title_matches)) = fuzzy_match(query, &item.title) {
                return Some(Ranked {
                    index,
                    score: score + 1000,
                    title_matches,
                });
            }
            fuzzy_match(query, &item.subtitle).map(|(score, _)| Ranked {
                index,
                score,
                title_matches: Vec::new(),
            })
        })
        .collect();
    out.sort_by_key(|r| std::cmp::Reverse(r.score));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(group: PaletteGroup, title: &str, subtitle: &str) -> PaletteItem {
        PaletteItem {
            group,
            title: title.into(),
            subtitle: subtitle.into(),
            hint: String::new(),
            target: PaletteTarget::Thread(ThreadId::new(title)),
        }
    }

    fn titles<'a>(items: &'a [PaletteItem], ranked: &[Ranked]) -> Vec<&'a str> {
        ranked
            .iter()
            .map(|r| items[r.index].title.as_str())
            .collect()
    }

    #[test]
    fn a_query_must_match_as_a_subsequence_ignoring_case() {
        assert!(fuzzy_match("ntd", "New thread").is_some());
        assert!(fuzzy_match("NEW", "new thread").is_some());
        assert!(fuzzy_match("tnw", "New thread").is_none(), "order matters");
        assert!(fuzzy_match("xyz", "New thread").is_none());
        assert_eq!(fuzzy_match("", "anything").unwrap().0, 0);
    }

    #[test]
    fn matched_positions_are_reported_for_highlighting() {
        let (_, positions) = fuzzy_match("nth", "New thread").unwrap();
        assert_eq!(positions, vec![0, 4, 5], "N, then the word start t, h");
    }

    #[test]
    fn prefixes_and_word_starts_beat_scattered_matches() {
        let items = vec![
            item(PaletteGroup::Thread, "Explain the relay pairing flow", ""),
            item(
                PaletteGroup::Thread,
                "Read through the orchestration docs",
                "",
            ),
            item(PaletteGroup::Thread, "Port the sidebar to GPUI", ""),
        ];
        // "port" is a prefix of one title and scattered in none of the others as a word.
        assert_eq!(
            titles(&items, &search(&items, "port"))[0],
            "Port the sidebar to GPUI"
        );
        // Initials across words.
        assert_eq!(
            titles(&items, &search(&items, "rtod"))[0],
            "Read through the orchestration docs"
        );
    }

    #[test]
    fn contiguous_runs_beat_gapped_matches() {
        let items = vec![
            item(PaletteGroup::Action, "Toggle diff panel", ""),
            item(PaletteGroup::Action, "Add environment", ""),
            item(PaletteGroup::Action, "Archive thread", ""),
        ];
        let ranked = search(&items, "diff");
        assert_eq!(titles(&items, &ranked), vec!["Toggle diff panel"]);
        // "ar" prefix-matches Archive, and is a weaker scattered match in "Add environment".
        let ranked = search(&items, "ar");
        assert_eq!(titles(&items, &ranked)[0], "Archive thread");
    }

    #[test]
    fn title_matches_outrank_subtitle_only_matches() {
        let items = vec![
            item(PaletteGroup::Thread, "Fix relay bug", "t3code"),
            item(PaletteGroup::Thread, "Update docs", "relay-server"),
        ];
        let ranked = search(&items, "relay");
        assert_eq!(
            titles(&items, &ranked),
            vec!["Fix relay bug", "Update docs"]
        );
        assert!(ranked[1].title_matches.is_empty());
    }

    #[test]
    fn an_empty_query_lists_everything_in_order_and_ties_keep_input_order() {
        let items = vec![
            item(PaletteGroup::Thread, "alpha", ""),
            item(PaletteGroup::Thread, "alpha", ""),
        ];
        assert_eq!(search(&items, "  ").len(), 2);
        let ranked = search(&items, "alpha");
        assert_eq!(
            ranked.iter().map(|r| r.index).collect::<Vec<_>>(),
            vec![0, 1]
        );
    }

    #[test]
    fn spaces_in_the_query_are_ignored() {
        assert!(fuzzy_match("new th", "New thread").is_some());
        assert_eq!(
            fuzzy_match("new th", "New thread").unwrap().1,
            fuzzy_match("newth", "New thread").unwrap().1
        );
    }
}

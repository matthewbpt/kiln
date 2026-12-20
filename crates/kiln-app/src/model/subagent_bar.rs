//! The bar a provider-native subagent thread shows where the composer would be (T3's
//! `ProviderSubagentBar`). Its provider runs it, so it takes no messages: the bar says what runs
//! it, how it is going and offers the way back to the parent.

use chrono::{DateTime, Utc};

use super::timeline::format_elapsed;
use super::{AppState, OptionValue, ProviderKind, ThreadId};

/// Where the subagent's work stands: its child thread's last runless `root_turn` node
/// (`deriveProviderSubagentStatus`).
#[derive(Clone, Debug, PartialEq)]
pub struct SubagentRun {
    pub state: SubagentState,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
}

/// The node's status as T3's `SUBAGENT_STATUS_LABELS` reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubagentState {
    Idle,
    Working,
    Waiting,
    Completed,
    Interrupted,
    Failed,
    Cancelled,
}

impl SubagentState {
    fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Working => "Working",
            Self::Waiting => "Waiting",
            Self::Completed => "Completed",
            Self::Interrupted => "Interrupted",
            Self::Failed => "Failed",
            Self::Cancelled => "Cancelled",
        }
    }

    /// Still going (`isOrchestrationV2WorkActive`).
    fn is_live(self) -> bool {
        matches!(self, Self::Working | Self::Waiting)
    }
}

/// What the bar shows.
#[derive(Clone, Debug, PartialEq)]
pub struct SubagentBar {
    pub provider: ProviderKind,
    pub model: String,
    pub effort: Option<String>,
    /// `None` until the subagent's work node arrives ("Starting").
    pub run: Option<SubagentRun>,
    /// The thread to go back to, when this client has it.
    pub parent: Option<ThreadId>,
}

impl SubagentBar {
    /// The visible status (`formatProviderSubagentStatus`): "Working 12s", "Completed in 1m 04s".
    pub fn status(&self, now: DateTime<Utc>) -> String {
        let Some(run) = &self.run else {
            return "Starting".to_owned();
        };
        let label = run.state.label();
        let live = run.state.is_live();
        if !live && run.state != SubagentState::Completed {
            return label.to_owned();
        }
        let end = if live { Some(now) } else { run.completed_at };
        let (Some(start), Some(end)) = (run.started_at, end) else {
            return label.to_owned();
        };
        let ms = ((end - start).num_milliseconds() / 1_000 * 1_000).max(1_000);
        let elapsed = format_elapsed(ms);
        if live {
            format!("{label} {elapsed}")
        } else {
            format!("{label} in {elapsed}")
        }
    }

    /// The screen-reader line, without the ticking elapsed time: "Haiku subagent: Working".
    pub fn announcement(&self) -> String {
        let model = match &self.effort {
            Some(effort) => format!("{}, {effort}", self.model),
            None => self.model.clone(),
        };
        let status = match &self.run {
            Some(run) => run.state.label(),
            None => "Starting",
        };
        format!("{model} subagent: {status}")
    }
}

/// The raw effort a selection names (`readSelectedEffortValue`).
fn effort(options: &[(String, OptionValue)]) -> Option<String> {
    const IDS: [&str; 7] = [
        "reasoningEffort",
        "effort",
        "reasoning",
        "variant",
        "reasoning_effort",
        "thinking_level",
        "thought_level",
    ];
    IDS.iter().find_map(|id| {
        options.iter().find_map(|(key, value)| match value {
            OptionValue::Choice(choice)
                if key == id && !choice.is_empty() && choice != "default" =>
            {
                Some(choice.clone())
            }
            _ => None,
        })
    })
}

impl AppState {
    pub(super) fn set_subagent_run(&mut self, thread: ThreadId, run: Option<SubagentRun>) {
        match run {
            Some(run) => self.subagent_runs.insert(thread, run),
            None => self.subagent_runs.remove(&thread),
        };
    }

    /// Whether a subagent thread's status counts up (the bar redraws each second while it does).
    pub fn subagent_is_live(&self, id: &ThreadId) -> bool {
        self.subagent_runs
            .get(id)
            .is_some_and(|run| run.state.is_live())
    }

    /// The bar for a thread its provider runs as a subagent (`isProviderNativeSubagentThread`);
    /// `None` for any other thread, which has a composer.
    pub fn subagent_bar(&self, id: &ThreadId) -> Option<SubagentBar> {
        let thread = self.threads.get(id)?;
        if !thread.lineage.provider_native() {
            return None;
        }
        let catalog = self.environment_of(id).map(|env| self.catalog_for(&env.id));
        let model = catalog.map_or_else(
            || thread.model.model.clone(),
            |catalog| catalog.model_label(&thread.model),
        );
        Some(SubagentBar {
            provider: thread.model.provider,
            model,
            effort: effort(&thread.model.options),
            run: self.subagent_runs.get(id).cloned(),
            parent: self.task_parent(id).map(|parent| parent.id.clone()),
        })
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone as _;

    use super::*;

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(1_700_000_000 + seconds, 0).unwrap()
    }

    fn bar(run: Option<SubagentRun>) -> SubagentBar {
        SubagentBar {
            provider: ProviderKind::ClaudeAgent,
            model: "Claude Haiku 4.5".into(),
            effort: None,
            run,
            parent: None,
        }
    }

    fn run(state: SubagentState, started: Option<i64>, completed: Option<i64>) -> SubagentRun {
        SubagentRun {
            state,
            started_at: started.map(at),
            completed_at: completed.map(at),
        }
    }

    #[test]
    fn the_status_reads_as_t3_formats_it() {
        let now = at(75);
        let status = |r| bar(r).status(now);
        assert_eq!(status(None), "Starting");
        assert_eq!(
            status(Some(run(SubagentState::Working, Some(0), None))),
            "Working 1m 15s"
        );
        assert_eq!(
            status(Some(run(SubagentState::Waiting, Some(75), None))),
            "Waiting 1s",
            "never less than a second"
        );
        assert_eq!(
            status(Some(run(SubagentState::Completed, Some(0), Some(12)))),
            "Completed in 12s"
        );
        assert_eq!(
            status(Some(run(SubagentState::Completed, Some(0), None))),
            "Completed"
        );
        assert_eq!(
            status(Some(run(SubagentState::Interrupted, Some(0), Some(5)))),
            "Interrupted"
        );
        assert_eq!(
            status(Some(run(SubagentState::Failed, None, None))),
            "Failed"
        );
        assert_eq!(
            status(Some(run(SubagentState::Cancelled, None, None))),
            "Cancelled"
        );
        assert_eq!(status(Some(run(SubagentState::Idle, None, None))), "Idle");
    }

    #[test]
    fn the_announcement_names_the_model_and_effort_without_the_clock() {
        let working = bar(Some(run(SubagentState::Working, Some(0), None)));
        assert_eq!(working.announcement(), "Claude Haiku 4.5 subagent: Working");
        let mut high = bar(None);
        high.effort = Some("high".into());
        assert_eq!(
            high.announcement(),
            "Claude Haiku 4.5, high subagent: Starting"
        );
    }

    #[test]
    fn effort_is_the_first_reasoning_option_set() {
        let choice = |k: &str, v: &str| (k.to_owned(), OptionValue::Choice(v.to_owned()));
        assert_eq!(effort(&[]), None);
        assert_eq!(effort(&[choice("variant", "default")]), None);
        assert_eq!(
            effort(&[choice("effort", "low"), choice("reasoningEffort", "high")]),
            Some("high".into())
        );
        assert_eq!(
            effort(&[("fastMode".into(), OptionValue::Flag(true))]),
            None
        );
    }
}

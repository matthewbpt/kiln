//! The failing checks in the Pull request tab, and what it says of the others.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{IconName, Sizable as _};
use gpui_kit::*;
use kiln_protocol::pull_request::PullRequestDetail;

use super::{Item, item_row, message, open_https};
use crate::model::pull_request_panel::{
    CheckSummary, FailingCheck, PullRequestResults, ThreadPullRequest, site_name,
};
use crate::theme::Tokens;
use crate::ui::Workspace;

impl Workspace {
    /// A row for each failing check.
    pub(super) fn render_failing_checks(
        &self,
        shown: &ThreadPullRequest,
        results: &PullRequestResults,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let progress = self
            .state
            .pull_request_progress(shown, &results.detail.facts.url);
        results
            .checks
            .failing
            .iter()
            .enumerate()
            .map(|(ix, check)| {
                let fix = self.fix_button(
                    ("pull-request-check-fix", ix),
                    format!("check {}", check.name),
                    {
                        let (results, check) = (results.clone(), check.clone());
                        Some(move || results.fix_check(&check))
                    },
                    cx,
                );
                item_row(
                    Item {
                        id: format!("pull-request-check-{ix}").into(),
                        accessible_name: check.accessible_name(),
                        title: check.name.clone(),
                        status: check.outcome.label(),
                        description: check.description.clone(),
                        progress: progress.check(check),
                        actions: open_button(ix, check, &results.detail)
                            .into_iter()
                            .chain(fix)
                            .collect(),
                    },
                    tokens,
                )
            })
            .collect()
    }
}

fn open_button(ix: usize, check: &FailingCheck, detail: &PullRequestDetail) -> Option<AnyElement> {
    let url = check.url.clone()?;
    let site = site_name(&url, Some(detail));
    Some(
        Button::new(("pull-request-check-open", ix))
            .ghost()
            .small()
            .icon(IconName::ExternalLink)
            .tooltip(format!("Open on {site}"))
            .accessibility_label(format!("Open check {} on {site}", check.name))
            .on_click(move |_, _, cx| open_https(&url, cx))
            .into_any_element(),
    )
}

/// How many checks have no result yet, and whether some could not be read.
pub(super) fn notes(checks: &CheckSummary, tokens: &Tokens) -> Vec<AnyElement> {
    let count = |n: usize, what: &str| {
        (n > 0).then(|| format!("{n} check{} {what}", if n == 1 { "" } else { "s" }))
    };
    let partial = checks
        .partial
        .then(|| "Only some of the checks could be read.".to_owned());
    [
        ("pull-request-running", count(checks.running, "running")),
        (
            "pull-request-waiting",
            count(checks.waiting, "awaiting action"),
        ),
        ("pull-request-partial", partial),
    ]
    .into_iter()
    .filter_map(|(id, text)| {
        let line = message(id, Role::Status, text?).text_color(tokens.muted_foreground);
        Some(line.into_any_element())
    })
    .collect()
}

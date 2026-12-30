//! **Fix all in this thread**, above the items of the Pull request tab, and what it leaves out.

use gpui_kit::*;
use kiln_protocol::composer_context::pull_request_fix::FINDING_LIMIT;

use super::{message, number};
use crate::model::pull_request_panel::{FixAllExtent, PullRequestResults, ThreadPullRequest};
use crate::theme::Tokens;
use crate::ui::Workspace;

impl Workspace {
    /// The button and what it leaves out, where the items' own buttons are. `results` is `None`
    /// while the pull request itself is unread; the button waits for that, and for the first
    /// answer about the comments, since a request for all of them can't be made without.
    pub(super) fn render_fix_all(
        &self,
        shown: &ThreadPullRequest,
        results: Option<&PullRequestResults>,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let extent = results.map(PullRequestResults::fix_all_extent);
        if extent.is_some_and(|extent| extent.included == 0) {
            return None;
        }
        let ready = results.filter(|results| {
            let comments = &results.comments;
            comments.last.is_some() || comments.failure.is_some()
        });
        let button = self.handoff_button(
            "pull-request-fix-all",
            "Fix all in this thread",
            format!(
                "Fix all items of pull request #{} in this thread",
                number(shown)
            ),
            ready.map(|results| {
                let results = results.clone();
                move || results.fix_all().handoff
            }),
            cx,
        )?;
        let notes = extent.into_iter().flat_map(left_out).map(|(id, text)| {
            message(id, Role::Status, text)
                .text_xs()
                .text_color(tokens.muted_foreground)
        });
        Some(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .items_start()
                .gap_1()
                .child(button)
                .children(notes)
                .into_any_element(),
        )
    }
}

fn left_out(extent: FixAllExtent) -> impl Iterator<Item = (&'static str, String)> {
    let FixAllExtent {
        omitted, wordless, ..
    } = extent;
    let over = (omitted > 0).then(|| {
        let buttons = if omitted == 1 {
            "It has its own button."
        } else {
            "They have their own buttons."
        };
        format!(
            "Fix all takes at most {FINDING_LIMIT} items, so it leaves out {omitted} of these. {buttons}"
        )
    });
    let silent = (wordless > 0).then(|| {
        let s = if wordless == 1 { "" } else { "s" };
        format!("Fix all leaves out {wordless} comment{s} with no visible text.")
    });
    [
        ("pull-request-fix-all-omitted", over),
        ("pull-request-fix-all-wordless", silent),
    ]
    .into_iter()
    .filter_map(|(id, text)| Some((id, text?)))
}

//! The review comments still to be dealt with, in the Pull request tab. Their text is shown as it
//! was written, never as Markdown, so nothing in it is loaded.

use chrono::Utc;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use kiln_protocol::pull_request::PullRequestDetail;

use super::fix::is_finished;
use super::{Item, alert, clock, failure_text, item_with_body, message, number, open_https};
use crate::model::pull_request_panel::{
    CommentsReading, ItemProgress, OutstandingComment, PullRequestResults, ThreadPullRequest,
    is_https, site_name,
};
use crate::theme::Tokens;
use crate::ui::Workspace;

impl Workspace {
    /// A row for each comment, then what is missing from them and where the rest is. `results` is
    /// `None` while the pull request itself is unread.
    pub(super) fn render_comments(
        &self,
        shown: &ThreadPullRequest,
        comments: &CommentsReading,
        results: Option<&PullRequestResults>,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let detail = results.map(|results| &*results.detail);
        let fixable = results.is_some() || !is_finished(shown);
        let url = results.map_or(&shown.url, |results| &results.detail.facts.url);
        let progress = self.state.pull_request_progress(shown, url);
        let mut rows: Vec<_> = comments
            .items()
            .iter()
            .enumerate()
            .map(|(ix, comment)| {
                let fix = fixable
                    .then(|| {
                        self.fix_button(
                            ("pull-request-comment-fix", ix),
                            comment.name(),
                            results.map(|results| {
                                let (results, comment) = (results.clone(), comment.clone());
                                move || results.fix_comment(&comment)
                            }),
                            cx,
                        )
                    })
                    .flatten();
                let open = open_button(ix, comment, shown, detail);
                let actions = open.into_iter().chain(fix).collect();
                comment_row(ix, comment, progress.comment(comment), actions, tokens)
            })
            .collect();
        let note = |id, text: &str| {
            message(id, Role::Status, text.to_owned())
                .text_color(tokens.muted_foreground)
                .into_any_element()
        };
        if comments.last.is_none() && comments.failure.is_none() {
            rows.push(note(
                "pull-request-comments-loading",
                "Reading review comments",
            ));
        }
        if comments.last.as_ref().is_some_and(|(last, _)| last.partial) {
            rows.push(note(
                "pull-request-comments-partial",
                "Only part of the review could be read. There may be more comments on GitHub.",
            ));
        }
        rows.extend(open_conversation(shown, detail));
        rows
    }
}

/// Why the comments could not be read, and how old those shown are.
pub(super) fn failure(
    comments: &CommentsReading,
    machine: &str,
    tokens: &Tokens,
) -> Option<impl IntoElement + use<>> {
    let reason = failure_text(comments.failure.as_ref()?, machine);
    let text = match &comments.last {
        Some((_, read_at)) => format!(
            "Couldn't refresh the review comments. {reason} These were read at {}.",
            clock(*read_at, Utc::now())
        ),
        None => format!("Couldn't read the review comments. {reason}"),
    };
    Some(alert("pull-request-comments-failure", text, tokens))
}

fn comment_row(
    ix: usize,
    comment: &OutstandingComment,
    progress: Option<ItemProgress>,
    actions: Vec<AnyElement>,
    tokens: &Tokens,
) -> AnyElement {
    let name = comment.name();
    let outdated = comment.is_outdated().then(|| "Outdated".to_owned());
    let mut accessible_name = format!("{}: {}", capitalized(&name), comment.status());
    if let Some(outdated) = &outdated {
        accessible_name.push_str(&format!(", {outdated}"));
    }
    let mut body: Vec<_> = comment
        .remarks
        .iter()
        .enumerate()
        .map(|(n, remark)| {
            let text = remark.text.as_deref().unwrap_or("No visible text");
            div()
                .id(SharedString::from(format!("pull-request-comment-{ix}-{n}")))
                .test_support()
                .role(Role::Paragraph)
                .aria_label(format!("{}: {text}", remark.author))
                .flex()
                .flex_col()
                .gap_0p5()
                .min_w_0()
                .text_sm()
                .child(
                    div()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(remark.author.clone()),
                )
                .child(
                    div()
                        .when(remark.text.is_none(), |text| {
                            text.text_color(tokens.muted_foreground)
                        })
                        .child(text.to_owned()),
                )
                .into_any_element()
        })
        .collect();
    if comment.unread > 0 {
        let replies = if comment.unread == 1 {
            "reply"
        } else {
            "replies"
        };
        let text = format!("{} more {replies} on GitHub", comment.unread);
        body.push(
            div()
                .id(("pull-request-comment-unread", ix))
                .test_support()
                .role(Role::Paragraph)
                .aria_label(text.clone())
                .text_xs()
                .text_color(tokens.muted_foreground)
                .child(text)
                .into_any_element(),
        );
    }
    item_with_body(
        Item {
            id: format!("pull-request-comment-{ix}").into(),
            accessible_name,
            title: comment
                .place()
                .unwrap_or_else(|| format!("Review by {}", comment.author())),
            status: comment.status(),
            description: outdated,
            progress,
            actions,
        },
        body,
        tokens,
    )
}

/// Opens the comment, or the pull request when its own link may not be followed.
fn open_button(
    ix: usize,
    comment: &OutstandingComment,
    shown: &ThreadPullRequest,
    detail: Option<&PullRequestDetail>,
) -> Option<AnyElement> {
    let url = [comment.url(), Some(&shown.url)]
        .into_iter()
        .flatten()
        .find(|url| is_https(url))?
        .to_owned();
    let site = site_name(&url, detail);
    Some(
        Button::new(("pull-request-comment-open", ix))
            .ghost()
            .small()
            .icon(IconName::ExternalLink)
            .tooltip(format!("Open on {site}"))
            .accessibility_label(format!("Open {} on {site}", comment.name()))
            .on_click(move |_, _, cx| open_https(&url, cx))
            .into_any_element(),
    )
}

/// Where the comments that aren't listed are: GitHub can't say which of them are dealt with.
fn open_conversation(
    shown: &ThreadPullRequest,
    detail: Option<&PullRequestDetail>,
) -> Option<AnyElement> {
    let url = Some(shown.url.clone()).filter(|url| is_https(url))?;
    let site = site_name(&url, detail);
    let button = Button::new("pull-request-conversation")
        .ghost()
        .small()
        .icon(IconName::ExternalLink)
        .label(format!("Open conversation on {site}"))
        .accessibility_label(format!(
            "Open the conversation of pull request #{} on {site}",
            number(shown)
        ))
        .on_click(move |_, _, cx| open_https(&url, cx));
    Some(div().flex().flex_none().child(button).into_any_element())
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

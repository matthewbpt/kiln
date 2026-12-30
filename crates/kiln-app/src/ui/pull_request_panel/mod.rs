//! The Pull request tab of the right panel: what is left to fix on the selected thread's pull
//! request, with links to GitHub. Each kind of item has a file of its own ([`checks`],
//! [`comments`]); they share [`item_row`] and the button that asks for a fix ([`fix`]);
//! [`fix_all`] asks for all of them at once.

mod checks;
mod comments;
mod fix;
mod fix_all;
mod picker;

use std::time::Instant;

use chrono::{DateTime, Local, Utc};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _, spinner::Spinner};
use gpui_kit::*;
use kiln_protocol::pull_request::PullRequestDetail;

use super::Workspace;
use super::diff_panel::centered;
use super::pull_requests::{state_color, state_glyph};
use super::right_panel::TOOLBAR_HEIGHT;
use crate::model::PullRequestState;
use crate::model::pull_request_panel::{
    ItemProgress, PullRequestContent, PullRequestResults, ReadFailure, ResultPart,
    ThreadPullRequest, is_https, site_name,
};
use crate::theme::{ActiveTokens as _, Tokens};

/// The next time the pull request on screen is to be read.
#[derive(Default)]
pub(super) struct NextRead {
    at: Option<Instant>,
    _timer: Option<Task<()>>,
}

impl Workspace {
    /// Reads the pull request if the tab is on screen and a read is due, and sets a timer for
    /// the next. Runs after every change to the workspace, so opening the tab, switching thread,
    /// closing Settings, the window coming back into view and the server's news all come through
    /// here.
    pub(super) fn read_pull_request_when_due(&mut self, cx: &mut Context<Self>) {
        let on_screen = self.window_visible
            && self.right_panel_shown()
            && self.state.right_panel().shows_pull_request()
            && !self.settings_open
            && self.scheduled.is_none();
        let now = cx.background_executor().now();
        let (command, next) = self.state.pull_request_reads(on_screen, now);
        if let Some(command) = command {
            self.execute(Some(command));
            cx.notify();
        }
        if next == self.pull_request_next_read.at {
            return;
        }
        self.pull_request_next_read = NextRead {
            at: next,
            _timer: next.map(|at| {
                cx.spawn(async move |this, cx| {
                    let wait = at.saturating_duration_since(now);
                    cx.background_executor().timer(wait).await;
                    let _ = this.update(cx, |this, cx| {
                        this.pull_request_next_read = NextRead::default();
                        this.read_pull_request_when_due(cx);
                    });
                })
            }),
        };
    }

    fn refresh_pull_request(&mut self, cx: &mut Context<Self>) {
        let now = cx.background_executor().now();
        let command = self.state.refresh_pull_request(now);
        self.execute(command);
        cx.notify();
    }

    /// The tab's toolbar and body.
    pub(super) fn render_pull_request_view(
        &mut self,
        cx: &mut Context<Self>,
    ) -> (Option<Div>, AnyElement) {
        let tokens = *cx.tokens();
        let Some(shown) = self.state.selected_pull_request() else {
            return (None, div().into_any_element());
        };
        let content = self.state.pull_request_content(&shown.target);
        let toolbar = self.pull_request_toolbar(&shown, &content, &tokens, cx);
        let machine = self.state.pull_request_machine(&shown.target);
        let body = match &content {
            PullRequestContent::Loading => centered(
                div()
                    .id("pull-request-loading")
                    .test_support()
                    .role(Role::Status)
                    .aria_label(format!("Reading pull request #{}", number(&shown)))
                    .child(Spinner::new().color(tokens.muted_foreground)),
                &tokens,
            ),
            PullRequestContent::Failed(failure) => {
                let retry = (*failure != ReadFailure::Unsupported).then(|| {
                    Button::new("pull-request-retry")
                        .outline()
                        .small()
                        .label("Retry")
                        .accessibility_label(format!(
                            "Retry reading pull request #{}",
                            number(&shown)
                        ))
                        .disabled(self.state.refreshing_pull_request(&shown.target))
                        .on_click(cx.listener(|this, _, _, cx| this.refresh_pull_request(cx)))
                });
                centered(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_2()
                        .max_w(px(360.))
                        .child(
                            message(
                                "pull-request-failure",
                                Role::Alert,
                                failure_text(failure, &machine),
                            )
                            .text_center()
                            .text_color(tokens.muted_foreground),
                        )
                        .children(retry),
                    &tokens,
                )
            }
            PullRequestContent::Read(results) => {
                let held_back = self.fix_held_back(&shown, &content, &tokens);
                self.pull_request_results(&shown, results, held_back, &machine, &tokens, cx)
            }
            PullRequestContent::CommentsOnly { comments, failure } => {
                let checks = format!(
                    "Couldn't read the checks. {}",
                    failure_text(failure, &machine)
                );
                items_list()
                    .child(alert("pull-request-stale", checks, &tokens))
                    .children(comments::failure(comments, &machine, &tokens))
                    .children(
                        (comments.is_complete() && comments.items().is_empty()).then(|| {
                            message(
                                "pull-request-nothing",
                                Role::Status,
                                "No unresolved review comments.".to_owned(),
                            )
                            .text_color(tokens.muted_foreground)
                        }),
                    )
                    .children(self.fix_held_back(&shown, &content, &tokens))
                    .children(
                        (!comments.items().is_empty() && !fix::is_finished(&shown))
                            .then(|| self.render_fix_all(&shown, None, &tokens, cx))
                            .flatten(),
                    )
                    .children(self.render_comments(&shown, comments, None, &tokens, cx))
                    .into_any_element()
            }
        };
        (Some(toolbar), body)
    }

    /// Which pull request this is, a link to it, when it was read, and **Refresh**.
    fn pull_request_toolbar(
        &self,
        shown: &ThreadPullRequest,
        content: &PullRequestContent,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Div {
        let results = match content {
            PullRequestContent::Read(results) => Some(results),
            _ => None,
        };
        let state = results.map(|results| results.state).or(shown.state);
        let title = results
            .map(|results| results.detail.facts.title.clone())
            .or_else(|| shown.title.clone());
        let number = number(shown);
        let refreshing = self.state.refreshing_pull_request(&shown.target);
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .h(px(TOOLBAR_HEIGHT))
            .px_3()
            .border_b_1()
            .border_color(tokens.border)
            .child(self.pull_request_title(shown, title, state, cx))
            .children(open_pull_request(
                shown,
                results.map(|results| &*results.detail),
            ))
            .children(state.map(|state| {
                div()
                    .id("pull-request-state")
                    .test_support()
                    .role(Role::Label)
                    .aria_label(format!("Pull request #{number} is {}", state.label()))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .text_xs()
                    .text_color(state_color(state, tokens))
                    .child(Icon::new(state_glyph(state)).xsmall())
                    .child(state.label())
            }))
            .child(div().flex_1())
            .children(results.map(|results| {
                message(
                    "pull-request-read-at",
                    Role::Label,
                    format!("Read {}", clock(results.read_at, Utc::now())),
                )
                .flex_none()
                .text_xs()
                .text_color(tokens.muted_foreground)
            }))
            .child(
                Button::new("pull-request-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .loading(refreshing)
                    .tooltip("Refresh")
                    .accessibility_label(format!("Refresh pull request #{number}"))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_pull_request(cx))),
            )
    }

    fn pull_request_results(
        &self,
        shown: &ThreadPullRequest,
        results: &PullRequestResults,
        fix_held_back: Option<AnyElement>,
        machine: &str,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let stale = results.stale.iter().map(|stale| {
            let (id, what, which) = match stale.part {
                ResultPart::Everything => ("pull-request-stale", "", "These results"),
                ResultPart::PullRequest => (
                    "pull-request-itself-stale",
                    " the pull request itself",
                    "Its title, branches and commit",
                ),
                ResultPart::Checks => ("pull-request-checks-stale", " the checks", "They"),
            };
            let reason = failure_text(&stale.failure, machine);
            let read_at = clock(stale.read_at, Utc::now());
            alert(
                id,
                format!("Couldn't refresh{what}. {reason} {which} were read at {read_at}."),
                tokens,
            )
        });
        let finished = match results.state {
            PullRequestState::Merged => Some("This pull request is merged."),
            PullRequestState::Closed => Some("This pull request is closed."),
            PullRequestState::Open | PullRequestState::Draft => None,
        };
        let body = items_list().children(stale);
        if let Some(finished) = finished {
            return body
                .child(
                    message("pull-request-finished", Role::Status, finished.to_owned())
                        .text_color(tokens.muted_foreground),
                )
                .into_any_element();
        }
        body.children(comments::failure(&results.comments, machine, tokens))
            .children(nothing_to_fix(results).map(|text| {
                message("pull-request-nothing", Role::Status, text.to_owned())
                    .text_color(tokens.muted_foreground)
            }))
            .children(fix_held_back)
            .children(self.render_fix_all(shown, Some(results), tokens, cx))
            .children(self.render_failing_checks(shown, results, tokens, cx))
            .children(checks::notes(&results.checks, tokens))
            .children(self.render_comments(shown, &results.comments, Some(results), tokens, cx))
            .into_any_element()
    }
}

/// What to say in place of an empty list: whether that is the final result.
fn nothing_to_fix(results: &PullRequestResults) -> Option<&'static str> {
    let checks = &results.checks;
    let comments = &results.comments;
    if checks.unreported {
        Some("No checks have reported yet.")
    } else if results.outstanding() > 0 {
        None
    } else if comments.last.is_none() {
        Some("No checks are failing.")
    } else if checks.running > 0 || checks.waiting > 0 || checks.partial || !comments.is_complete()
    {
        Some("Nothing to fix so far.")
    } else {
        Some("Nothing to fix.")
    }
}

/// Opens the pull request itself.
fn open_pull_request(
    shown: &ThreadPullRequest,
    detail: Option<&PullRequestDetail>,
) -> Option<Button> {
    let url = Some(shown.url.clone()).filter(|url| is_https(url))?;
    let site = site_name(&url, detail);
    Some(
        Button::new("pull-request-open")
            .ghost()
            .small()
            .icon(IconName::ExternalLink)
            .tooltip(format!("Open on {site}"))
            .accessibility_label(format!("Open pull request #{} on {site}", number(shown)))
            .on_click(move |_, _, cx| open_https(&url, cx)),
    )
}

fn number(shown: &ThreadPullRequest) -> u64 {
    shown.target.reference.number
}

/// Opens a link found in GitHub's data, if it is one that may be opened.
pub(super) fn open_https(url: &str, cx: &mut App) {
    if is_https(url) {
        cx.open_url(url);
    }
}

/// One thing to fix: what it is, how it stands, more about it, and what can be done.
struct Item {
    id: SharedString,
    /// All of it but `progress` in words: plain text is not in the accessibility tree by itself.
    accessible_name: String,
    title: String,
    status: &'static str,
    description: Option<String>,
    /// Whether it was asked for already.
    progress: Option<ItemProgress>,
    actions: Vec<AnyElement>,
}

fn item_row(item: Item, tokens: &Tokens) -> AnyElement {
    item_with_body(item, vec![], tokens)
}

/// An [`Item`] with more below it, over the row's whole width.
fn item_with_body(item: Item, body: Vec<AnyElement>, tokens: &Tokens) -> AnyElement {
    let accessible_name = match item.progress {
        Some(progress) => format!("{}. {}", item.accessible_name, progress.label()),
        None => item.accessible_name,
    };
    let heading = div()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap_0p5()
                .child(div().text_sm().child(item.title))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_x_2()
                        .text_xs()
                        .child(div().text_color(tokens.error_foreground).child(item.status))
                        .children(item.progress.map(|progress| progress.label()))
                        .children(
                            item.description
                                .map(|text| div().text_color(tokens.muted_foreground).child(text)),
                        ),
                ),
        )
        .children(item.actions);
    div()
        .id(item.id)
        .test_support()
        .role(Role::Group)
        .aria_label(accessible_name)
        .flex()
        .flex_col()
        .flex_none()
        .gap_2()
        .px_3()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(tokens.border)
        .child(heading)
        .children(body)
        .into_any_element()
}

/// Where the items go: a column that scrolls.
fn items_list() -> Stateful<Div> {
    div()
        .id("pull-request-items")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        .p_3()
        .gap_3()
}

/// A read that failed, above what is still shown.
fn alert(id: &'static str, text: String, tokens: &Tokens) -> impl IntoElement + use<> {
    message(id, Role::Alert, text)
        .p_2()
        .rounded_md()
        .bg(tokens.warning_surface)
        .text_color(tokens.warning_foreground)
}

/// A line of text that is in the accessibility tree.
fn message(
    id: &'static str,
    role: Role,
    text: String,
) -> impl StatefulInteractiveElement + Styled + ParentElement + IntoElement + use<> {
    div()
        .id(id)
        .test_support()
        .role(role)
        .aria_label(text.clone())
        .text_sm()
        .child(text)
}

/// Why the pull request could not be read, naming the machine whose setup or connection it is.
fn failure_text(failure: &ReadFailure, machine: &str) -> String {
    match failure {
        ReadFailure::Unsupported => {
            "This server can't show pull request checks and comments".to_owned()
        }
        ReadFailure::Setup(requirement) => {
            format!("{machine} can't read this pull request. {requirement}")
        }
        ReadFailure::NotConnected => format!("{machine} is not connected."),
        ReadFailure::Other(reason) => reason.clone(),
    }
}

/// `14:32`, with the day when that isn't today.
fn clock(at: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let (at, now) = (at.with_timezone(&Local), now.with_timezone(&Local));
    let format = if at.date_naive() == now.date_naive() {
        "%H:%M"
    } else {
        "%b %-d, %H:%M"
    };
    at.format(format).to_string()
}

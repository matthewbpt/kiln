//! The **Fix in this thread** buttons of the Pull request tab.

use gpui_kit::component::button::Button;
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::*;
use kiln_protocol::composer_context::pull_request_fix::Handoff;

use super::message;
use crate::model::files::TabId;
use crate::model::pull_request_panel::{FixAvailability, PullRequestContent, ThreadPullRequest};
use crate::model::{PullRequestState, ThreadId};
use crate::theme::Tokens;
use crate::ui::Workspace;

const QUESTION_PENDING: &str =
    "The agent is waiting for an answer. Answer or dismiss its question to ask for a fix.";
const UNREAD: &str = "The pull request's branch isn't known yet, so a fix can't be asked for. Refresh to read it again.";

/// Whether the thread's link says there is nothing left to fix. What is read of the pull request
/// itself is newer, so this counts only without it.
pub(super) fn is_finished(shown: &ThreadPullRequest) -> bool {
    matches!(
        shown.state,
        Some(PullRequestState::Closed | PullRequestState::Merged)
    )
}

impl Workspace {
    /// The button that asks for `item` ("check Linux") to be fixed: `handoff` makes the request
    /// from what is on screen, and is `None` while the pull request itself is unread. No button in
    /// a thread without a composer.
    pub(super) fn fix_button(
        &self,
        id: impl Into<ElementId>,
        item: String,
        handoff: Option<impl Fn() -> Handoff + 'static>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let name = format!("Fix {item} in this thread");
        self.handoff_button(id, "Fix in this thread", name, handoff, cx)
    }

    /// A button that puts a request in the thread's message: [`Self::fix_button`] with words of
    /// its own.
    pub(super) fn handoff_button(
        &self,
        id: impl Into<ElementId>,
        label: &'static str,
        accessible_name: String,
        handoff: Option<impl Fn() -> Handoff + 'static>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let availability = self.state.fix_availability();
        if availability == FixAvailability::Never {
            return None;
        }
        let thread = self.state.selected()?.clone();
        Some(
            Button::new(id)
                .outline()
                .small()
                .label(label)
                .accessibility_label(accessible_name)
                .disabled(availability != FixAvailability::Ready || handoff.is_none())
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(handoff) = &handoff {
                        this.ask_for_fix(&thread, &handoff(), window, cx)
                    }
                }))
                .into_any_element(),
        )
    }

    /// Why the buttons of the items in `content` are disabled, when there are any.
    pub(super) fn fix_held_back(
        &self,
        shown: &ThreadPullRequest,
        content: &PullRequestContent,
        tokens: &Tokens,
    ) -> Option<AnyElement> {
        let unread = matches!(content, PullRequestContent::CommentsOnly { .. });
        if content.outstanding() == 0 || (unread && is_finished(shown)) {
            return None;
        }
        let why = match self.state.fix_availability() {
            FixAvailability::Never => return None,
            FixAvailability::QuestionPending => QUESTION_PENDING,
            FixAvailability::Ready if unread => UNREAD,
            FixAvailability::Ready => return None,
        };
        Some(
            message("pull-request-fix-held-back", Role::Status, why.to_owned())
                .text_color(tokens.muted_foreground)
                .into_any_element(),
        )
    }

    /// Puts a request in the thread's message, for the user to read, change and send.
    fn ask_for_fix(
        &mut self,
        thread: &ThreadId,
        handoff: &Handoff,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = self.composer.read(cx).value().to_string();
        let Some(text) = self.state.add_handoff(thread, handoff, &text) else {
            return;
        };
        self.set_composer_text(&text, window, cx);
        self.composer.update(cx, |composer, cx| {
            let end = composer.value().len();
            composer.set_selected_range(end..end, cx)
        });
        self.composer_text_replaced(cx);
        self.activate_file_tab(&TabId::Chat, cx);
        self.composer.focus_handle(cx).focus(window, cx);
        cx.notify();
    }
}

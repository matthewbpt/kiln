//! The **Fix in this thread** buttons of the Pull request tab.

use gpui_kit::component::button::Button;
use gpui_kit::component::{Disableable as _, Sizable as _};
use gpui_kit::*;
use kiln_protocol::composer_context::pull_request_fix::Handoff;

use super::message;
use crate::model::ThreadId;
use crate::model::files::TabId;
use crate::model::pull_request_panel::{FixAvailability, PullRequestResults};
use crate::theme::Tokens;
use crate::ui::Workspace;

const QUESTION_PENDING: &str =
    "The agent is waiting for an answer. Answer or dismiss its question to ask for a fix.";

impl Workspace {
    /// The button that asks for `item` ("check Linux") to be fixed: `handoff` makes the request
    /// from what is on screen. `None` in a thread without a composer.
    pub(super) fn fix_button(
        &self,
        id: impl Into<ElementId>,
        item: String,
        handoff: impl Fn() -> Handoff + 'static,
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
                .label("Fix in this thread")
                .accessibility_label(format!("Fix {item} in this thread"))
                .disabled(availability != FixAvailability::Ready)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.ask_for_fix(&thread, &handoff(), window, cx)
                }))
                .into_any_element(),
        )
    }

    /// Why the buttons are disabled, when there are any.
    pub(super) fn fix_held_back(
        &self,
        results: &PullRequestResults,
        tokens: &Tokens,
    ) -> Option<AnyElement> {
        let held_back = !results.checks.failing.is_empty()
            && self.state.fix_availability() == FixAvailability::QuestionPending;
        held_back.then(|| {
            message(
                "pull-request-fix-held-back",
                Role::Status,
                QUESTION_PENDING.to_owned(),
            )
            .text_color(tokens.muted_foreground)
            .into_any_element()
        })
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

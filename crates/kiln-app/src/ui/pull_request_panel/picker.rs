//! Which of a thread's pull requests the tab shows: the toolbar's title, which is a picker when
//! there are several, and the thread menu's **Show checks and comments**.

use gpui_kit::component::Sizable as _;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::*;
use kiln_protocol::orchestration::PullRequestKey;

use super::message;
use crate::model::pull_request_panel::ThreadPullRequest;
use crate::model::{PanelView, PullRequestState, ThreadId};
use crate::ui::Workspace;
use crate::ui::manage::accessible_menu_button;

/// How much of a title fits a menu row beside the number and the state.
const TITLE_CHARS: usize = 48;

impl Workspace {
    /// Opens the right panel on one of a thread's pull requests.
    pub(in crate::ui) fn show_pull_request(
        &mut self,
        thread: &ThreadId,
        key: &PullRequestKey,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.choose_pull_request(thread, key);
        self.select_thread(thread, window, cx);
        self.show_right_panel(PanelView::PullRequest, cx);
    }

    /// The number and title of the pull request shown: a picker if the thread has others.
    /// `title` and `state` are the latest known.
    pub(super) fn pull_request_title(
        &self,
        shown: &ThreadPullRequest,
        title: Option<String>,
        state: Option<PullRequestState>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = named(shown, title.as_deref());
        let thread = self.state.selected_thread();
        let all = thread.map(|thread| self.state.thread_pull_requests(thread));
        let (Some(thread), Some(all)) = (thread, all.filter(|all| all.len() > 1)) else {
            return message("pull-request-title", Role::Label, label)
                .min_w_0()
                .truncate()
                .into_any_element();
        };
        let items: Vec<_> = all
            .into_iter()
            .map(|one| {
                let chosen = one.key == shown.key;
                let (title, state) = if chosen {
                    (title.clone(), state)
                } else {
                    (one.title.clone(), one.state)
                };
                // One the server hasn't read shows as open, as in the thread menu.
                let state = state.unwrap_or(PullRequestState::Open).label();
                let title = title.as_deref().map(shorten);
                let label = format!("{} · {state}", named(&one, title.as_deref()));
                (label, chosen, one.key)
            })
            .collect();
        let (entity, thread) = (cx.entity().downgrade(), thread.id.clone());
        let picker = accessible_menu_button(Button::new("pull-request-picker"))
            .ghost()
            .small()
            .max_w_full()
            .accessibility_label(format!("{label}, choose a pull request"))
            .label(label)
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                items
                    .iter()
                    .fold(menu.scrollable(true), |menu, (label, chosen, key)| {
                        let (entity, thread, key) = (entity.clone(), thread.clone(), key.clone());
                        menu.item(PopupMenuItem::new(label.clone()).checked(*chosen).on_click(
                            move |_, _, cx| {
                                let _ = entity.update(cx, |this, cx| {
                                    this.state.choose_pull_request(&thread, &key);
                                    cx.notify();
                                });
                            },
                        ))
                    })
            });
        div().min_w_0().child(picker).into_any_element()
    }
}

fn named(one: &ThreadPullRequest, title: Option<&str>) -> String {
    match title {
        Some(title) => format!("{} {title}", one.name),
        None => one.name.clone(),
    }
}

fn shorten(title: &str) -> String {
    match title.char_indices().nth(TITLE_CHARS) {
        Some((end, _)) => format!("{}…", title[..end].trim_end()),
        None => title.to_owned(),
    }
}

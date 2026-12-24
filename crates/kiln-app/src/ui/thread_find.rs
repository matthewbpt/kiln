use gpui_kit::base::TestTextExt as _;
use gpui_kit::component::Disableable as _;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use crate::model::{ItemId, ItemKind, ThreadId};
use crate::theme::Tokens;

pub(super) struct ThreadFind {
    thread: ThreadId,
    input: Entity<InputState>,
    previous_focus: Option<FocusHandle>,
    current: Option<ItemId>,
    _subscription: Subscription,
}

impl Workspace {
    pub(super) fn open_thread_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(thread) = self.state.selected().cloned() else {
            return;
        };
        // What it searches is the conversation.
        self.state.show_conversation(&thread, true);
        if let Some(find) = self
            .thread_find
            .as_ref()
            .filter(|find| find.thread == thread)
        {
            find.input.read(cx).focus_handle(cx).focus(window, cx);
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find in thread"));
        let previous_focus = window.focused(cx);
        let subscription = cx.subscribe_in(&input, window, |this, _, event, _, cx| match event {
            InputEvent::Change => this.move_thread_find(0, cx),
            InputEvent::PressEnter { shift, .. } => {
                this.move_thread_find(if *shift { -1 } else { 1 }, cx)
            }
            _ => {}
        });
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.thread_find = Some(ThreadFind {
            thread,
            input,
            previous_focus,
            current: None,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn close_thread_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(find) = self.thread_find.take() {
            if let Some(focus) = find.previous_focus {
                focus.focus(window, cx);
            }
            cx.notify();
        }
    }

    fn thread_find_matches(&self, find: &ThreadFind, cx: &App) -> Vec<(usize, ItemId)> {
        let query = find.input.read(cx).value().trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        self.state
            .transcript(&find.thread)
            .items()
            .iter()
            .enumerate()
            .filter_map(|(ix, item)| {
                let text = match &item.kind {
                    ItemKind::UserMessage { text, .. } => text,
                    ItemKind::AssistantMessage { markdown, .. }
                    | ItemKind::ProposedPlan { markdown, .. } => markdown,
                    _ => return None,
                };
                text.to_lowercase()
                    .contains(&query)
                    .then(|| (ix, item.id.clone()))
            })
            .collect()
    }

    fn move_thread_find(&mut self, direction: isize, cx: &mut Context<Self>) {
        let Some(find) = self.thread_find.as_ref().filter(|find| {
            self.state.selected() == Some(&find.thread) && self.state.active_file().is_none()
        }) else {
            return;
        };
        let matches = self.thread_find_matches(find, cx);
        let selected = match direction {
            0 => matches.first(),
            _ if matches.is_empty() => None,
            _ => {
                let current = matches
                    .iter()
                    .position(|(_, id)| Some(id) == find.current.as_ref());
                let index = current.map_or_else(
                    || if direction < 0 { matches.len() - 1 } else { 0 },
                    |index| {
                        (index as isize + direction).rem_euclid(matches.len() as isize) as usize
                    },
                );
                matches.get(index)
            }
        };
        self.select_thread_find_match(selected);
        cx.notify();
    }

    pub(super) fn refresh_thread_find(&mut self, cx: &App) {
        let Some(find) = self.thread_find.as_ref().filter(|find| {
            self.state.selected() == Some(&find.thread)
                && self.state.active_file().is_none()
                && !self.state.is_drafting()
                && !find.input.read(cx).value().trim().is_empty()
        }) else {
            return;
        };
        let matches = self.thread_find_matches(find, cx);
        if matches
            .iter()
            .all(|(_, id)| Some(id) != find.current.as_ref())
        {
            self.select_thread_find_match(matches.first());
        }
    }

    fn select_thread_find_match(&mut self, selected: Option<&(usize, ItemId)>) {
        if let Some(find) = &mut self.thread_find {
            find.current = selected.map(|(_, id)| id.clone());
        }
        if let Some((item, _)) = selected
            && let Some(row) = self.reveal_item(*item)
        {
            self.transcript.set_follow_mode(FollowMode::Normal);
            self.transcript.scroll_to_reveal_item(row);
        }
    }

    pub(super) fn is_thread_find_hit(&self, thread: &ThreadId, id: &ItemId) -> bool {
        self.thread_find
            .as_ref()
            .is_some_and(|find| &find.thread == thread && find.current.as_ref() == Some(id))
    }

    pub(super) fn render_thread_find(
        &self,
        thread: &ThreadId,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let find = self
            .thread_find
            .as_ref()
            .filter(|find| &find.thread == thread)?;
        let matches = self.thread_find_matches(find, cx);
        let position = matches
            .iter()
            .position(|(_, id)| Some(id) == find.current.as_ref());
        let count = if matches.is_empty() {
            "No matches".to_owned()
        } else {
            format!(
                "{} / {}",
                position.map_or(0, |index| index + 1),
                matches.len()
            )
        };
        Some(
            div()
                .id("thread-find")
                .test_support()
                .flex()
                .items_center()
                .justify_end()
                .gap_2()
                .px_4()
                .py_1()
                .border_b_1()
                .border_color(tokens.border)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_thread_find(window, cx);
                        cx.stop_propagation();
                    }
                }))
                .child(div().w(px(240.)).child(Input::new(&find.input)))
                .when(!find.input.read(cx).value().trim().is_empty(), |bar| {
                    bar.child(div().test_text(count.clone()).child(count))
                })
                .child(
                    Button::new("thread-find-previous")
                        .ghost()
                        .label("↑")
                        .disabled(matches.is_empty())
                        .on_click(cx.listener(|this, _, _, cx| this.move_thread_find(-1, cx))),
                )
                .child(
                    Button::new("thread-find-next")
                        .ghost()
                        .label("↓")
                        .disabled(matches.is_empty())
                        .on_click(cx.listener(|this, _, _, cx| this.move_thread_find(1, cx))),
                )
                .child(
                    Button::new("thread-find-close")
                        .ghost()
                        .label("Close")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.close_thread_find(window, cx)),
                        ),
                )
                .into_any_element(),
        )
    }
}

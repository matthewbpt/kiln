//! The new-thread page's base-branch picker: a search box over the project's refs, listed a page at
//! a time (`vcs.listRefs` with `query` and `cursor`), as T3's `WorktreeBaseBranchPicker` does. The
//! machine does the searching, so a repository with thousands of refs stays usable; scrolling to
//! the end of the list (or clicking its last row) asks for the next page.

use gpui_kit::assets::IconName as AssetIcon;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use crate::theme::ActiveTokens as _;

const ROW_HEIGHT: f32 = 30.;
const VISIBLE_ROWS: f32 = 10.;
/// How near the end of the list a scroll must get to ask for the next page.
const LOAD_MORE_MARGIN: f32 = 60.;

pub(super) struct BranchPickerState {
    input: Entity<InputState>,
    selected: usize,
    scroll: ScrollHandle,
    _subscription: Subscription,
}

impl Workspace {
    pub fn branch_picker_open(&self) -> bool {
        self.branch_picker.is_some()
    }

    pub(super) fn open_branch_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.branch_picker.is_some() {
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Search branches…"));
        let subscription = cx.subscribe_in(
            &input,
            window,
            |this, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let query = input.read(cx).value().to_string();
                    let command = this.state.set_draft_branch_query(&query);
                    this.execute(command);
                    if let Some(picker) = &mut this.branch_picker {
                        picker.selected = 0;
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.pick_selected_branch(window, cx),
                _ => {}
            },
        );
        input.read(cx).focus_handle(cx).focus(window, cx);
        self.branch_picker = Some(BranchPickerState {
            input,
            selected: 0,
            scroll: ScrollHandle::new(),
            _subscription: subscription,
        });
        cx.notify();
    }

    pub(super) fn close_branch_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.branch_picker.take().is_some() {
            // The next time it opens, it lists everything again.
            let command = self.state.set_draft_branch_query("");
            self.execute(command);
            self.composer.focus_handle(cx).focus(window, cx);
            cx.notify();
        }
    }

    fn pick_branch(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.state.set_draft_base_branch(name);
        self.close_branch_picker(window, cx);
    }

    fn pick_selected_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picker) = self.state.draft_branch_picker() else {
            return;
        };
        let selected = self.branch_picker.as_ref().map_or(0, |p| p.selected);
        if let Some(choice) = picker.choices.get(selected) {
            self.pick_branch(&choice.name.clone(), window, cx);
        }
    }

    /// Up / down in the search box move the highlighted row.
    pub(super) fn move_branch_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(picker) = self.state.draft_branch_picker() else {
            return;
        };
        let Some(open) = &mut self.branch_picker else {
            return;
        };
        if picker.choices.is_empty() {
            return;
        }
        let last = picker.choices.len() - 1;
        open.selected = (open.selected as isize + delta).clamp(0, last as isize) as usize;
        open.scroll.scroll_to_item(open.selected);
        cx.notify();
    }

    /// Asks for the next page when the list is scrolled near its end.
    fn load_more_branches(&mut self, cx: &mut Context<Self>) {
        let command = self.state.load_more_draft_refs();
        if command.is_some() {
            self.execute(command);
            cx.notify();
        }
    }

    fn near_the_end(&self) -> bool {
        self.branch_picker.as_ref().is_some_and(|p| {
            let (offset, max) = (p.scroll.offset().y, p.scroll.max_offset().y);
            // Nothing to scroll yet (not laid out) is not "at the end".
            max > px(0.) && offset <= -(max - px(LOAD_MORE_MARGIN))
        })
    }

    /// Opens the picker with `query` typed in (scripted setups, screenshots).
    pub fn show_branch_picker(&mut self, query: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.open_branch_picker(window, cx);
        if let Some(picker) = &self.branch_picker {
            picker.input.update(cx, |input, cx| {
                input.set_value(query.to_owned(), window, cx)
            });
        }
    }

    pub(super) fn render_branch_picker(
        &mut self,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let picker = self.state.draft_branch_picker();
        let open = self.branch_picker.as_ref().expect("the picker is open");
        let selected = open.selected;

        let Some(picker) = picker else {
            return div().into_any_element();
        };
        // Scrolled near the end: ask for the next page once this frame is done.
        if picker.has_more && !picker.loading && self.near_the_end() {
            let this = cx.entity();
            cx.defer(move |cx| this.update(cx, |this, cx| this.load_more_branches(cx)));
        }
        let rows = picker.choices.iter().enumerate().map(|(ix, choice)| {
            let name = choice.name.clone();
            div()
                .id(SharedString::from(format!("branch-row-{ix}")))
                .test_support()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .px_3()
                .h(px(ROW_HEIGHT))
                .rounded_md()
                .text_sm()
                .cursor_pointer()
                .when(ix == selected, |d| d.bg(tokens.accent))
                .hover(|s| s.bg(tokens.accent))
                .on_click(
                    cx.listener(move |this, _, window, cx| this.pick_branch(&name, window, cx)),
                )
                .child(
                    Icon::new(AssetIcon::GitBranch)
                        .small()
                        .text_color(tokens.muted_foreground),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(choice.name.clone()),
                )
                .when(choice.is_remote, |d| {
                    d.child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(tokens.muted_foreground)
                            .child("remote"),
                    )
                })
                .when(choice.selected, |d| {
                    d.child(Icon::new(IconName::Check).small())
                })
        });

        let status = if let Some(error) = &picker.error {
            Some(error.clone())
        } else if picker.loading && picker.choices.is_empty() {
            Some("Loading refs…".to_owned())
        } else if picker.loading {
            Some("Loading more refs…".to_owned())
        } else if picker.has_more {
            picker
                .total
                .map(|total| format!("Showing {} of {total} refs", picker.choices.len()))
        } else if picker.choices.is_empty() {
            Some("No matching refs".to_owned())
        } else {
            None
        };
        let on = picker.start_from_origin;

        let card = div()
            .id("branch-picker")
            .test_support()
            .key_context("Palette")
            .flex()
            .flex_col()
            .w(px(420.))
            .p_2()
            .rounded_xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.popover)
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(Input::new(&open.input).appearance(false).bordered(false))
            .child(div().h(px(1.)).my_1().bg(tokens.border))
            .child(
                div()
                    .id("branch-list")
                    .test_support()
                    .flex()
                    .flex_col()
                    .max_h(px(VISIBLE_ROWS * ROW_HEIGHT))
                    .overflow_y_scroll()
                    .track_scroll(&open.scroll)
                    // Repaint, so the end of the list is noticed.
                    .on_scroll(cx.listener(|_, _, _, cx| cx.notify()))
                    .children(rows)
                    .when(picker.has_more && !picker.loading, |d| {
                        d.child(
                            div()
                                .id("branch-load-more")
                                .test_support()
                                .flex_none()
                                .px_3()
                                .h(px(ROW_HEIGHT))
                                .flex()
                                .items_center()
                                .text_sm()
                                .text_color(tokens.muted_foreground)
                                .cursor_pointer()
                                .hover(|s| s.text_color(tokens.foreground))
                                .on_click(cx.listener(|this, _, _, cx| this.load_more_branches(cx)))
                                .child("Load more…"),
                        )
                    }),
            )
            .when_some(status, |d, text| {
                d.child(
                    div()
                        .id("branch-status")
                        .test_support()
                        .px_3()
                        .py_1()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(text),
                )
            })
            .child(div().h(px(1.)).my_1().bg(tokens.border))
            .child(
                div()
                    .id("branch-origin")
                    .test_support()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .h(px(ROW_HEIGHT))
                    .rounded_md()
                    .text_sm()
                    .cursor_pointer()
                    .hover(|s| s.bg(tokens.accent))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.set_draft_start_from_origin(!on);
                        cx.notify();
                    }))
                    .child(
                        div()
                            .w(px(16.))
                            .when(on, |d| d.child(Icon::new(IconName::Check).small())),
                    )
                    .child("Start from origin"),
            );

        div()
            .id("branch-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_start()
            .justify_center()
            .pt(px(96.))
            .bg(black().opacity(0.25))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.close_branch_picker(window, cx)),
            )
            .child(card)
            .into_any_element()
    }
}

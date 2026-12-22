//! Quoted terminal output in the UI: "Add to chat" from a terminal, the chip it leaves in the
//! composer (click it to read the excerpt), and the chips a sent message shows. The rules are
//! `model::composer_context`'s.

use gpui_kit::component::input::InlineToken;
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use kiln_protocol::composer_context::{self as wire, TerminalExcerpt};

use super::Workspace;
use super::terminal_pane::TerminalPane;
use super::thread_view::code_block;
use crate::model::composer_context::{numbered_lines, terminal_links};
use crate::model::{ItemId, ThreadId};
use crate::theme::Tokens;

const QUESTION_PENDING: &str = "Terminal output can't be added to a question answer. Answer or dismiss the question first, then add it to chat.";

/// The spaces that were put around a chip because the text around it had none.
#[derive(Clone, Copy)]
pub(super) struct AddedSpaces {
    pub(super) before: bool,
    pub(super) after: bool,
}

/// A chip of a sent message that opens what the message quotes. `name` is its accessible name.
pub(super) fn message_chip(
    id: String,
    icon: Icon,
    label: &str,
    name: String,
    open: bool,
    tokens: &Tokens,
) -> impl StatefulInteractiveElement + IntoElement + use<> {
    div()
        .id(SharedString::from(id))
        .test_support()
        .role(Role::Button)
        .aria_label(name)
        .aria_expanded(open)
        .tab_index(0)
        .flex()
        .items_center()
        .max_w_full()
        .gap_1()
        .px_2()
        .py_1()
        .rounded_md()
        .border_1()
        .border_color(tokens.border)
        .bg(tokens.muted)
        .text_xs()
        .cursor_pointer()
        .child(icon.xsmall().flex_none())
        .child(div().min_w_0().truncate().child(label.to_owned()))
}

impl Workspace {
    /// Adds the selected output of `pane` to the thread's draft. `expected` is what the
    /// selection said when the menu opened: if output moved it since, nothing is added.
    pub(super) fn add_terminal_to_chat(
        &mut self,
        thread: &ThreadId,
        pane: &Entity<TerminalPane>,
        expected: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.selected() != Some(thread) {
            return;
        }
        let Some((serial, label)) = self.terminals.get(thread).and_then(|t| {
            t.panes
                .iter()
                .position(|tab| &tab.pane == pane)
                .map(|ix| (ix, t.panes[ix].label.clone()))
        }) else {
            return;
        };
        if self.state.pending_question().is_some() {
            self.info = Some(QUESTION_PENDING.to_owned());
            cx.notify();
            return;
        }
        if !self.state.can_add_to_message() {
            return;
        }
        let (title, snapshot) = {
            let pane = pane.read(cx);
            (pane.title().to_owned(), pane.selection_snapshot())
        };
        let Some(snapshot) = snapshot.filter(|s| s.text == expected) else {
            return;
        };
        let terminal_label = if title.trim().is_empty() {
            label
        } else {
            title
        };
        let terminal_label: String = terminal_label
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let excerpt = TerminalExcerpt::new(
            &uuid::Uuid::new_v4().to_string(),
            &format!("term-{}", serial + 1),
            &terminal_label,
            (snapshot.line_start, snapshot.line_end),
            &snapshot.text,
        );
        let Some(reference) = self.state.add_terminal_excerpt(thread, excerpt) else {
            return;
        };
        self.insert_composer_reference(&reference, window, cx);
        self.composer.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Puts a link at the composer's remembered caret as a chip.
    fn insert_composer_reference(
        &mut self,
        reference: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(link) = terminal_links(reference).into_iter().next() else {
            return;
        };
        let token = InlineToken::new(
            wire::href("terminal", &link.context_id),
            reference.to_owned(),
        )
        .with_label(link.label);
        self.insert_composer_token(token, window, cx);
    }

    /// Puts a chip at the composer's remembered caret, with a space on each side if the text
    /// around it has none. Returns which spaces it added, or `None` if the chip did not go in.
    pub(super) fn insert_composer_token(
        &mut self,
        token: InlineToken,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AddedSpaces> {
        let spaces = self.composer.update(cx, |composer, cx| {
            let text = composer.value().to_string();
            let at = composer.cursor().min(text.len());
            let before = at != 0 && !text[..at].ends_with(char::is_whitespace);
            let after = !text[at..].starts_with(char::is_whitespace);
            if before {
                composer.insert(" ", window, cx);
            }
            let at = composer.cursor();
            composer
                .replace_range_with_token(at..at, token, window, cx)
                .ok()?;
            if after {
                composer.insert(" ", window, cx);
            }
            Some(AddedSpaces { before, after })
        });
        self.composer_text_replaced(cx);
        spaces
    }

    /// The composer's text was changed for the user: the draft follows, and the suggestion
    /// popup looks again.
    pub(super) fn composer_text_replaced(&mut self, cx: &App) {
        let value = self.composer.read(cx).value().to_string();
        self.state.set_draft(value);
        self.menu_synced = None;
    }

    /// Opens (or closes) the excerpt behind a composer chip.
    pub(super) fn inspect_composer_context(&mut self, context_id: String, cx: &mut Context<Self>) {
        self.inspected_context = if self.inspected_context.as_ref() == Some(&context_id) {
            None
        } else {
            Some(context_id)
        };
        cx.notify();
    }

    /// The excerpt a composer chip was clicked to read, above the text field.
    pub(super) fn render_composer_excerpt(
        &mut self,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let id = self.inspected_context.clone()?;
        let Some(excerpt) = self
            .state
            .composer_excerpts()
            .iter()
            .find(|e| e.context_id == id)
            .cloned()
        else {
            self.inspected_context = None;
            return None;
        };
        let label = excerpt.label();
        Some(
            div()
                .id("composer-excerpt")
                .test_support()
                .flex()
                .flex_col()
                .gap_1()
                .px_2()
                .pt_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_xs()
                        .text_color(tokens.muted_foreground)
                        .child(Icon::new(IconName::SquareTerminal).xsmall())
                        .child(div().flex_1().truncate().child(label.clone()))
                        .child(
                            div()
                                .id("composer-excerpt-close")
                                .test_support()
                                .role(Role::Button)
                                .aria_label(format!("Hide {label}"))
                                .tab_index(0)
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.inspected_context = None;
                                    cx.notify();
                                }))
                                .child(Icon::new(IconName::Close).xsmall()),
                        ),
                )
                .child(
                    code_block(&numbered_lines(&excerpt), tokens)
                        .id("composer-excerpt-text")
                        .max_h(px(180.))
                        .overflow_y_scroll(),
                )
                .into_any_element(),
        )
    }

    /// The chips of the output a sent message quotes; each opens the excerpt it captured.
    pub(super) fn render_message_excerpts(
        &mut self,
        message: &ItemId,
        text: &str,
        excerpts: &[TerminalExcerpt],
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let mut shown: Vec<&TerminalExcerpt> = Vec::new();
        for link in terminal_links(text) {
            if let Some(e) = excerpts.iter().find(|e| e.context_id == link.context_id)
                && !shown.iter().any(|s| s.context_id == e.context_id)
            {
                shown.push(e);
            }
        }
        if shown.is_empty() {
            return None;
        }
        let rows = shown.into_iter().map(|excerpt| {
            let key = ItemId::new(format!("{}#{}", message.as_str(), excerpt.context_id));
            let open = self.state.is_expanded(&key);
            let label = excerpt.label();
            let toggle = key.clone();
            div()
                .flex()
                .flex_col()
                .items_end()
                .gap_1()
                .child(
                    message_chip(
                        format!("context-chip-{}", key.as_str()),
                        Icon::new(IconName::SquareTerminal),
                        &label,
                        format!(
                            "{label}, {} captured output",
                            if open { "hide" } else { "show" }
                        ),
                        open,
                        tokens,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.toggle_item_expanded(&toggle);
                        cx.notify();
                    })),
                )
                .when(open, |d| {
                    d.child(code_block(&numbered_lines(excerpt), tokens).max_w_full())
                })
        });
        Some(div().flex().flex_col().items_end().gap_1().children(rows))
    }
}

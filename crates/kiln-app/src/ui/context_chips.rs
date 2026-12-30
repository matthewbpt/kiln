//! Excerpts in the UI, of terminal output and of diffs with a comment: "Add to chat" from a
//! terminal (a diff's is in `diff_comment`), the chip an excerpt leaves in the composer (click it
//! to read the excerpt), and the chips a sent message shows. The rules are
//! `model::composer_context`'s.

use gpui_kit::assets::IconName as AssetIcon;
use gpui_kit::component::input::InlineToken;
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use kiln_protocol::composer_context::{self as wire, Excerpt, TerminalExcerpt};

use super::Workspace;
use super::terminal_pane::TerminalPane;
use super::thread_view::{code_block, mono_font};
use crate::model::composer_context::{excerpt_links, numbered_lines};
use crate::model::{ItemId, ReviewComment, ThreadId};
use crate::theme::Tokens;

pub(super) const QUESTION_PENDING: &str = "This can't be added to a question answer. Answer or dismiss the question first, then add it to chat.";

/// The icon of an excerpt's chip, by its link's kind.
pub(super) fn excerpt_icon(kind: &str) -> Icon {
    if kind == "terminal" {
        Icon::new(IconName::SquareTerminal)
    } else {
        Icon::new(AssetIcon::MessageSquareText)
    }
}

fn icon_of(excerpt: &Excerpt) -> Icon {
    excerpt_icon(match excerpt {
        Excerpt::Terminal(_) => "terminal",
        Excerpt::Review(_) => "review-comment",
    })
}

/// A line of a file as the changes view draws it: tabs as spaces, no carriage return.
pub(super) fn shown_line(text: &str) -> String {
    text.trim_end_matches('\r').replace('\t', "    ")
}

/// The lines a comment is about, colored as in the changes view. Long ones scroll.
pub(super) fn diff_block(
    id: impl Into<ElementId>,
    comment: &ReviewComment,
    tokens: &Tokens,
) -> Stateful<Div> {
    // T3 also quotes files, whose lines can start with these signs for other reasons.
    let is_diff = comment.fence_language.as_deref().unwrap_or("diff") == "diff";
    let line = |text: &str| {
        let color = match text.as_bytes().first() {
            Some(b'+') if is_diff => Some((tokens.success, tokens.success_foreground)),
            Some(b'-') if is_diff => Some((tokens.error, tokens.error_foreground)),
            _ => None,
        };
        let muted = is_diff && text.starts_with("@@");
        div()
            .px_3()
            .when(muted, |d| d.text_color(tokens.muted_foreground))
            .when_some(color, |d, (bg, fg)| d.bg(bg.opacity(0.13)).text_color(fg))
            // An empty line keeps its height.
            .child(if text.is_empty() {
                " ".to_owned()
            } else {
                shown_line(text)
            })
    };
    div()
        .id(id)
        .role(Role::Group)
        // Plain text is not in the accessibility tree by itself.
        .aria_label(format!("Lines: {}", comment.diff))
        .max_h(px(180.))
        .w_full()
        .overflow_y_scroll()
        .py_2()
        .rounded_md()
        .border_1()
        .border_color(tokens.border)
        .bg(tokens.code_background)
        .font_family(mono_font())
        .text_xs()
        .children(comment.diff.trim_end_matches('\n').split('\n').map(line))
}

/// What an excerpt captured: the output, or the file, the comment and the lines it is about.
fn excerpt_body(id: String, excerpt: &Excerpt, tokens: &Tokens) -> AnyElement {
    let comment = match excerpt {
        Excerpt::Terminal(excerpt) => {
            return code_block(&numbered_lines(excerpt), tokens)
                .id(SharedString::from(id))
                .max_w_full()
                .max_h(px(180.))
                .overflow_y_scroll()
                .into_any_element();
        }
        Excerpt::Review(comment) => comment,
    };
    let place = format!(
        "{} · {} · {}",
        comment.file_path, comment.section_title, comment.range_label
    );
    div()
        .flex()
        .flex_col()
        .w_full()
        .gap_2()
        .child(
            div()
                .truncate()
                .text_xs()
                .text_color(tokens.muted_foreground)
                .child(place),
        )
        .when(!comment.text.trim().is_empty(), |d| {
            d.child(
                div()
                    .id(SharedString::from(format!("{id}-comment")))
                    .test_support()
                    .role(Role::Paragraph)
                    .aria_label(format!("Comment: {}", comment.text))
                    .max_h(px(160.))
                    .overflow_y_scroll()
                    .text_sm()
                    .child(comment.text.clone()),
            )
        })
        .when(!comment.diff.trim().is_empty(), |d| {
            d.child(diff_block(SharedString::from(id), comment, tokens).test_support())
        })
        .into_any_element()
}

/// The spaces that were put around a chip because the text around it had none.
#[derive(Clone, Copy)]
pub(super) struct AddedSpaces {
    pub(super) before: bool,
    pub(super) after: bool,
}

/// A chip of a sent message that opens what the message quotes (`on_click`). `name` is its
/// accessible name.
pub(super) fn message_chip(
    id: String,
    icon: Icon,
    label: &str,
    name: String,
    open: bool,
    tokens: &Tokens,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(SharedString::from(id))
        .test_support()
        .role(Role::Button)
        .aria_label(name)
        .on_click(on_click)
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
        if self.refuse_without_composer(cx) {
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
        self.add_excerpt_to_chat(thread, Excerpt::Terminal(excerpt), window, cx);
    }

    /// Whether the open thread runs in the terminal, so there is no message to add to: says so.
    pub(super) fn refuse_without_composer(&mut self, cx: &mut Context<Self>) -> bool {
        let refused = self
            .state
            .selected()
            .is_some_and(|id| self.state.runs_in_terminal(id));
        if refused {
            self.info = Some(kiln_protocol::terminal_thread::MESSAGE_REFUSED.to_owned());
            cx.notify();
        }
        refused
    }

    /// Puts `excerpt` in the thread's draft, as a chip at the message's caret, and goes there.
    /// Whether it did.
    pub(super) fn add_excerpt_to_chat(
        &mut self,
        thread: &ThreadId,
        excerpt: Excerpt,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(reference) = self.state.add_excerpt(thread, excerpt) else {
            return false;
        };
        if self
            .insert_composer_reference(&reference, window, cx)
            .is_none()
        {
            return false;
        }
        self.composer.focus_handle(cx).focus(window, cx);
        cx.notify();
        true
    }

    /// Puts a link at the composer's remembered caret as a chip.
    fn insert_composer_reference(
        &mut self,
        reference: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AddedSpaces> {
        let link = excerpt_links(reference).into_iter().next()?;
        let token = InlineToken::new(
            wire::href(&link.kind, &link.context_id),
            reference.to_owned(),
        )
        .with_label(link.label);
        self.insert_composer_token(token, window, cx)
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
            .find(|e| e.context_id() == id)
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
                        .child(icon_of(&excerpt).xsmall())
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
                .child(excerpt_body(
                    "composer-excerpt-text".to_owned(),
                    &excerpt,
                    tokens,
                ))
                .into_any_element(),
        )
    }

    /// The chips of the excerpts a sent message holds; each opens the excerpt it captured.
    pub(super) fn render_message_excerpts(
        &mut self,
        message: &ItemId,
        text: &str,
        excerpts: &[Excerpt],
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let mut shown: Vec<&Excerpt> = Vec::new();
        for link in excerpt_links(text) {
            if let Some(e) = excerpts.iter().find(|e| e.context_id() == link.context_id)
                && !shown.iter().any(|s| s.context_id() == e.context_id())
            {
                shown.push(e);
            }
        }
        if shown.is_empty() {
            return None;
        }
        let rows = shown.into_iter().map(|excerpt| {
            let key = ItemId::new(format!("{}#{}", message.as_str(), excerpt.context_id()));
            let open = self.state.is_expanded(&key);
            let label = excerpt.label();
            let toggle = key.clone();
            let what = match excerpt {
                Excerpt::Terminal(_) => "captured output",
                Excerpt::Review(comment) if comment.pull_request.is_some() => "pull request",
                Excerpt::Review(comment) if comment.diff.trim().is_empty() => "comment",
                Excerpt::Review(_) => "comment and captured lines",
            };
            div()
                .flex()
                .flex_col()
                .items_end()
                .max_w_full()
                .gap_1()
                .child(message_chip(
                    format!("context-chip-{}", key.as_str()),
                    icon_of(excerpt),
                    &label,
                    format!("{label}, {} {what}", if open { "hide" } else { "show" }),
                    open,
                    tokens,
                    cx.listener(move |this, _, _, cx| {
                        this.state.toggle_item_expanded(&toggle);
                        cx.notify();
                    }),
                ))
                .when(open, |d| {
                    d.child(excerpt_body(
                        format!("context-text-{}", key.as_str()),
                        excerpt,
                        tokens,
                    ))
                })
        });
        Some(
            div()
                .flex()
                .flex_col()
                .items_end()
                .max_w_full()
                .gap_1()
                .children(rows),
        )
    }
}

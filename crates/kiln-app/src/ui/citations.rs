//! Quoting assistant responses in the UI (spec: `docs/reference/selection-quotes.md`): **Cite**
//! beside words selected in a response, the chip it leaves in the composer and the panel that
//! edits the chip's comment, the quotes a sent message shows, and going back to the response a
//! quote came from. The rules are `model::citations`'s.
//!
//! The chip's text is the whole quote, comment included, and a comment is written into it as it
//! is typed: sending, switching threads and keeping drafts need to know nothing of the panel.

use std::cell::Cell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::time::Duration;

use gpui_kit::assets::IconName as AssetIcon;
use gpui_kit::base::{ElementExt as _, TextSelection};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{InlineToken, InputEvent, Textarea, TextareaState};
use gpui_kit::component::text::{RangeHighlight, TextViewState};
use gpui_kit::component::{Disableable as _, Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use kiln_protocol::assistant_citation::{collect, comment_too_long};
use kiln_protocol::composer_context::parse_href;

use super::context_chips::{AddedSpaces, message_chip};
use super::{CiteSelectionFocus, EditCitationComment, Workspace};
use crate::model::ItemId;
use crate::model::citations::{AssistantCitation, CitationStep, quotable_text, response_markdown};
use crate::model::files::TabId;
use crate::theme::{ActiveTokens as _, Tokens};

/// What the ids of quote chips in the composer start with.
const CHIP: &str = "t3-citation-chip:";
const COMMENT_TOO_LONG: &str = "Keep the comment under 8,000 characters.";
/// How long the quoted words stay lit in the response they came from (T3's pulse).
const HIGHLIGHT_TIME: Duration = Duration::from_secs(3);

/// Which words are selected: the response, and their bytes in its rendered text.
type SelectionKey = (ItemId, Range<usize>);

/// The view's side of quotes.
pub(super) struct Citations {
    /// The rendered text of the open thread's responses, kept so that a response that is drawn
    /// again (streaming, scrolled away and back) keeps its selection.
    texts: HashMap<ItemId, (Entity<TextViewState>, Subscription)>,
    /// The selection **Cite** is offered for, as of this frame.
    offer: Option<Offer>,
    /// A selection the user dismissed the offer of.
    dismissed: Option<SelectionKey>,
    pointer: Rc<Cell<Pointer>>,
    /// Where the offer sits: how far from its row's top left the pointer let go.
    anchor: Option<(SelectionKey, Point<Pixels>)>,
    cite_focus: FocusHandle,
    editor: Option<CommentEditor>,
    /// A response being scrolled to, until its text is there to light the quote up in.
    arriving: Option<(ItemId, AssistantCitation)>,
    /// The response with words lit up, and what puts them out.
    lit: Option<(WeakEntity<TextViewState>, Task<()>)>,
}

/// Words selected in one response.
#[derive(Clone, PartialEq)]
struct Offer {
    key: SelectionKey,
    citation: AssistantCitation,
    /// Under the pointer that made the selection, in the window.
    position: Point<Pixels>,
}

/// The left button, as far as a selection cares.
#[derive(Clone, Copy, Default)]
struct Pointer {
    down: bool,
    /// Where it was last let go.
    released: Option<Point<Pixels>>,
    /// Where the offer was drawn: a press there is not a new selection.
    toolbar: Option<Bounds<Pixels>>,
}

/// The panel above the composer that shows a chip's quote and edits its comment.
struct CommentEditor {
    /// The chip's id.
    chip: SharedString,
    /// The quote as it was before editing.
    original: AssistantCitation,
    /// For a quote just cited, the spaces put around it. Cancelling takes it all out again.
    inserted: Option<AddedSpaces>,
    comment: Entity<TextareaState>,
    _changes: Subscription,
}

impl Citations {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            texts: HashMap::new(),
            offer: None,
            dismissed: None,
            pointer: Default::default(),
            anchor: None,
            cite_focus: cx.focus_handle(),
            editor: None,
            arriving: None,
            lit: None,
        }
    }

    pub(super) fn offers_cite(&self) -> bool {
        self.offer.is_some()
    }

    /// Forgets the responses `keep` does not name (another thread's, or removed ones).
    pub(super) fn retain(&mut self, keep: impl Fn(&ItemId) -> bool) {
        self.texts.retain(|item, _| keep(item));
    }
}

/// The chip of a quote in the composer's text. Each has an id of its own, so the same words
/// quoted twice are two chips with two comments.
pub(super) fn citation_token(citation: &AssistantCitation) -> InlineToken {
    chip_token(format!("{CHIP}{}", uuid::Uuid::new_v4()).into(), citation)
}

fn chip_token(id: SharedString, citation: &AssistantCitation) -> InlineToken {
    InlineToken::new(id, citation.marker())
        .with_label(format!("Cited response: {}", citation.label()))
}

pub(super) fn is_citation_chip(token: &InlineToken) -> bool {
    token.id().starts_with(CHIP)
}

fn chip_citation(token: &InlineToken) -> Option<AssistantCitation> {
    collect(token.text()).into_iter().next().map(|o| o.citation)
}

/// What a quote's chip shows of it.
pub(super) fn chip_label(token: &InlineToken) -> String {
    chip_citation(token).map_or_else(|| token.label().to_string(), |c| c.label())
}

pub(super) fn quote_icon() -> Icon {
    Icon::new(AssetIcon::MessageSquareQuote)
}

impl Workspace {
    // ---- responses ---------------------------------------------------------------------------

    /// The text of a response, up to date with `source`.
    pub(super) fn response_text(
        &mut self,
        item: &ItemId,
        source: &SharedString,
        cx: &mut Context<Self>,
    ) -> Entity<TextViewState> {
        let (state, _) = self.citations.texts.entry(item.clone()).or_insert_with(|| {
            let state = cx.new(|cx| TextViewState::markdown(source, cx));
            // Its selection and its parses decide what this view offers and lights up.
            let changes = cx.observe(&state, |_, _, cx| cx.notify());
            (state, changes)
        });
        state.update(cx, |state, cx| state.set_text(source, cx));
        state.clone()
    }

    /// The Markdown a response is drawn from: file paths in it are links.
    pub(super) fn response_source(&mut self, item: &ItemId, markdown: &str) -> SharedString {
        let root = self
            .list_thread
            .as_ref()
            .and_then(|t| self.state.file_root_of(t))
            .map(|r| r.cwd);
        match &root {
            Some(root) => self.linkified_markdown(item.as_str(), markdown, root),
            None => SharedString::from(markdown.to_owned()),
        }
    }

    // ---- Cite --------------------------------------------------------------------------------

    /// Brings what is offered, edited and being gone to in line with this frame.
    pub(super) fn sync_citations(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.light_up_arrival(cx);
        self.sync_comment_editor(cx);
        let chat_shown = !self.has_dialog_open()
            && self.palette.is_none()
            && self
                .state
                .selected()
                .is_some_and(|thread| self.state.files().active_tab(thread) == TabId::Chat);
        self.citations.offer = if chat_shown {
            self.selected_quote(window, cx)
                .filter(|(key, _)| self.citations.dismissed.as_ref() != Some(key))
                .and_then(|(key, citation)| {
                    let position = self.offer_position(&key)?;
                    Some(Offer {
                        key,
                        citation,
                        position,
                    })
                })
        } else {
            None
        };
        if self.citations.offer.is_none() {
            let mut pointer = self.citations.pointer.get();
            pointer.toolbar = None;
            self.citations.pointer.set(pointer);
        }
    }

    /// The window's selection as a quote, when it is a finished one within a single response.
    fn selected_quote(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(SelectionKey, AssistantCitation)> {
        if self.citations.pointer.get().down
            || !self.state.can_cite()
            || !TextSelection::has_selection(window, cx)
        {
            return None;
        }
        let mut selected = self.citations.texts.iter().filter_map(|(item, (text, _))| {
            let words = text.read(cx).selected_text();
            (!words.trim().is_empty()).then_some((item, text, words))
        });
        let (item, text, words) = selected.next()?;
        if selected.next().is_some() {
            return None;
        }
        let (item, text) = (item.clone(), text.clone());
        // Anything selected outside the response is in the window's text but not in its own.
        if TextSelection::selected_text(window, cx).trim() != words.trim() {
            return None;
        }
        let text = text.read(cx);
        let rendered = text.rendered_text();
        let range = selected_range(
            rendered.as_str(),
            words.trim(),
            text.selected_source_range()
                .and_then(|source| rendered.range_for_source(source)),
        )?;
        let citation = self.state.cite(&item, rendered.as_str(), range.clone())?;
        Some(((item, range), citation))
    }

    /// Where to offer citing `key`: where the pointer let go, moving with the response as it
    /// scrolls; at the response's top for a selection made without it. `None` while that is
    /// outside the conversation's viewport.
    fn offer_position(&mut self, key: &SelectionKey) -> Option<Point<Pixels>> {
        let thread = self.list_thread.as_ref()?;
        let row = self.rows.iter().position(|row| {
            let items = self.state.transcript(thread).items();
            row.item_indices()
                .iter()
                .any(|ix| items.get(*ix).is_some_and(|item| item.id == key.0))
        })?;
        let row = self.transcript.bounds_for_item(row)?;
        let viewport = self.transcript.viewport_bounds();
        if self.citations.anchor.as_ref().map(|(at, _)| at) != Some(key) {
            let mut pointer = self.citations.pointer.get();
            let from = pointer
                .released
                .take()
                .filter(|at| viewport.contains(at))
                .unwrap_or_else(|| point(viewport.center().x, row.top().max(viewport.top())));
            self.citations.pointer.set(pointer);
            self.citations.anchor = Some((key.clone(), from - row.origin));
        }
        let position = row.origin + self.citations.anchor.as_ref()?.1;
        (viewport.top()..=viewport.bottom())
            .contains(&position.y)
            .then_some(position)
    }

    /// Follows the left button wherever it is pressed and let go. Drawn with the conversation.
    pub(super) fn selection_pointer(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let pointer = self.citations.pointer.clone();
        let this = cx.entity().downgrade();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let pressed = pointer.clone();
                let on_press = this.clone();
                window.on_mouse_event(move |event: &MouseDownEvent, phase, _, cx| {
                    let mut now = pressed.get();
                    if phase != DispatchPhase::Capture
                        || event.button != MouseButton::Left
                        || now.toolbar.is_some_and(|b| b.contains(&event.position))
                    {
                        return;
                    }
                    now.down = true;
                    pressed.set(now);
                    let _ = on_press.update(cx, |this, cx| {
                        this.citations.dismissed = None;
                        this.citations.anchor = None;
                        cx.notify();
                    });
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    let mut now = pointer.get();
                    if phase != DispatchPhase::Capture
                        || event.button != MouseButton::Left
                        || !now.down
                    {
                        return;
                    }
                    now.down = false;
                    now.released = Some(event.position);
                    pointer.set(now);
                    let _ = this.update(cx, |_, cx| cx.notify());
                });
            },
        )
        .absolute()
        .size_0()
    }

    /// **Cite**, under the words selected in a response.
    pub(super) fn render_cite_offer(
        &self,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let offer = self.citations.offer.as_ref()?;
        let too_long = offer.citation.too_long();
        let pointer = self.citations.pointer.clone();
        let button = Button::new("cite-selection")
            .ghost()
            .small()
            .icon(quote_icon())
            .track_focus(&self.citations.cite_focus)
            .disabled(too_long)
            .label(if too_long {
                "Shorten selection"
            } else {
                "Cite"
            })
            .accessibility_label(if too_long {
                "Selection is too long to cite"
            } else {
                "Cite selection in composer"
            })
            .on_click(cx.listener(|this, _, window, cx| this.cite_selection(window, cx)));
        let toolbar = div()
            .id("selection-actions")
            .test_support()
            .role(Role::Toolbar)
            .aria_label("Selection actions")
            .relative()
            .occlude()
            .p_0p5()
            .rounded_lg()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.popover)
            .shadow_md()
            .child(button)
            .on_prepaint(move |bounds, _, _| {
                let mut now = pointer.get();
                now.toolbar = Some(bounds);
                pointer.set(now);
            })
            .keep_text_selection("keep-selection");
        Some(
            deferred(
                anchored()
                    .position(offer.position + point(px(4.), px(10.)))
                    .snap_to_window_with_margin(px(8.))
                    .child(toolbar),
            )
            .into_any_element(),
        )
    }

    pub(super) fn focus_cite(
        &mut self,
        _: &CiteSelectionFocus,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &self.citations.offer {
            Some(offer)
                if !offer.citation.too_long() && !self.citations.cite_focus.is_focused(window) =>
            {
                self.citations.cite_focus.focus(window, cx);
                cx.notify();
            }
            _ => cx.propagate(),
        }
    }

    /// Escape: stops offering to cite this selection. Whether there was an offer.
    pub(super) fn dismiss_cite(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(offer) = self.citations.offer.take() else {
            return false;
        };
        if self.citations.cite_focus.is_focused(window) {
            self.focus.focus(window, cx);
        }
        self.citations.dismissed = Some(offer.key);
        cx.notify();
        true
    }

    /// Puts the selected words in the composer as a chip, at its caret, and asks for a comment.
    fn cite_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Read again: the response may have changed since the offer was drawn.
        let Some((_, citation)) = self
            .selected_quote(window, cx)
            .filter(|(_, citation)| !citation.too_long())
        else {
            return;
        };
        // One being written stays, saying so, while it is too long.
        if !self.finish_comment(cx) {
            return;
        }
        let token = citation_token(&citation);
        let chip = token.id().clone();
        let Some(spaces) = self.insert_composer_token(token, window, cx) else {
            return;
        };
        TextSelection::clear(window, cx);
        self.citations.offer = None;
        self.edit_comment(chip, citation, Some(spaces), window, cx);
    }

    // ---- a chip's comment --------------------------------------------------------------------

    /// A chip was pressed: shows its quote and comment, or puts them away.
    pub(super) fn toggle_citation_chip(
        &mut self,
        token: &InlineToken,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let open = self
            .citations
            .editor
            .as_ref()
            .is_some_and(|editor| &editor.chip == token.id());
        if !self.finish_comment(cx) {
            return;
        }
        if open {
            self.composer.focus_handle(cx).focus(window, cx);
        } else if let Some(citation) = chip_citation(token) {
            self.edit_comment(token.id().clone(), citation, None, window, cx);
        }
    }

    /// The quote's or excerpt's chip the composer's caret touches, or has selected.
    fn chip_at_caret(&self, cx: &App) -> Option<InlineToken> {
        let composer = self.composer.read(cx);
        let caret = composer.selected_range();
        composer
            .tokens()
            .iter()
            .filter(|span| {
                is_citation_chip(span.token()) || parse_href(span.token().id()).is_some()
            })
            .find(|span| {
                let chip = span.range();
                caret.start <= chip.end && chip.start <= caret.end
            })
            .map(|span| span.token().clone())
    }

    pub(super) fn caret_touches_quote(&self, cx: &App) -> bool {
        self.chip_at_caret(cx).is_some()
    }

    pub(super) fn edit_citation_at_caret(
        &mut self,
        _: &EditCitationComment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(token) = self.chip_at_caret(cx) {
            self.open_composer_chip(&token, window, cx);
        }
    }

    /// Shows what a quote's or an excerpt's chip holds, or puts it away.
    pub(super) fn open_composer_chip(
        &mut self,
        token: &InlineToken,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if is_citation_chip(token) {
            self.toggle_citation_chip(token, window, cx);
        } else if let Some((_, id)) = parse_href(token.id()) {
            self.inspect_composer_context(id, cx);
        }
    }

    fn edit_comment(
        &mut self,
        chip: SharedString,
        citation: AssistantCitation,
        inserted: Option<AddedSpaces>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let comment = cx.new(|cx| {
            TextareaState::new(window, cx)
                .submit_on_enter(true)
                .auto_grow(1, 5)
                .placeholder("Add an optional comment…")
        });
        comment.update(cx, |field, cx| {
            let text = citation.comment.clone().unwrap_or_default();
            let end = text.len();
            field.set_value(text, window, cx);
            field.set_selected_range(end..end, cx);
        });
        let changes = cx.subscribe_in(&comment, window, |this, _, event, window, cx| match event {
            InputEvent::Change => this.write_comment(window, cx),
            InputEvent::PressEnter {
                shift: false,
                secondary,
            } if this.finish_comment(cx) => {
                this.composer.focus_handle(cx).focus(window, cx);
                if *secondary {
                    this.submit_composer(window, cx);
                }
            }
            _ => {}
        });
        comment.focus_handle(cx).focus(window, cx);
        self.citations.editor = Some(CommentEditor {
            chip,
            original: citation,
            inserted,
            comment,
            _changes: changes,
        });
        cx.notify();
    }

    /// Writes the comment as typed so far into its chip. The chip takes what fits of one that is
    /// too long, and [`Self::finish_comment`] refuses until it is shorter.
    fn write_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.notify();
        let Some(editor) = &self.citations.editor else {
            return;
        };
        let comment = editor.comment.read(cx).value().to_string();
        let citation = editor.original.clone().with_comment(&comment);
        let chip = editor.chip.clone();
        self.replace_chip(&chip, &citation, window, cx);
    }

    /// Changes the quote a chip holds, leaving the caret where it is in the text around it.
    fn replace_chip(
        &mut self,
        chip: &SharedString,
        citation: &AssistantCitation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let token = chip_token(chip.clone(), citation);
        self.composer.update(cx, |composer, cx| {
            let Some(old) = composer
                .tokens()
                .iter()
                .find(|span| span.token().id() == chip)
                .filter(|span| span.token() != &token)
                .map(|span| span.range())
            else {
                return;
            };
            let caret = composer.selected_range();
            let length = token.text().len();
            let moved = |at: usize| {
                if at >= old.end {
                    at - old.end + old.start + length
                } else {
                    at
                }
            };
            let caret = moved(caret.start)..moved(caret.end);
            if composer
                .replace_range_with_token(old.clone(), token, window, cx)
                .is_ok()
            {
                composer.set_selected_range(caret, cx);
            }
        });
        self.composer_text_replaced(cx);
    }

    /// Closes the comment panel, whose text the chip already has. Refuses, leaving it open,
    /// while the comment is too long.
    pub(super) fn finish_comment(&mut self, cx: &mut Context<Self>) -> bool {
        if self.comment_too_long(cx) {
            return false;
        }
        self.close_comment_editor();
        cx.notify();
        true
    }

    fn comment_too_long(&self, cx: &App) -> bool {
        self.citations
            .editor
            .as_ref()
            .is_some_and(|editor| comment_too_long(&editor.comment.read(cx).value()))
    }

    fn close_comment_editor(&mut self) {
        self.citations.editor = None;
    }

    /// Puts the chip back as it was: its old comment, or, when it was only just cited, no chip.
    fn cancel_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.citations.editor.take() else {
            return;
        };
        match editor.inserted {
            None => self.replace_chip(&editor.chip, &editor.original, window, cx),
            Some(AddedSpaces { before, after }) => {
                self.composer.update(cx, |composer, cx| {
                    let Some(chip) = composer
                        .tokens()
                        .iter()
                        .find(|span| span.token().id() == &editor.chip)
                        .map(|span| span.range())
                    else {
                        return;
                    };
                    let text = composer.value();
                    let start =
                        chip.start - usize::from(before && text[..chip.start].ends_with(' '));
                    let end = chip.end + usize::from(after && text[chip.end..].starts_with(' '));
                    composer.set_selected_range(start..end, cx);
                    composer.replace("", window, cx);
                });
                self.composer_text_replaced(cx);
            }
        }
        self.composer.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Escape while the comment panel is open: cancels it, or, from the message field, only
    /// closes it. Whether there was one.
    pub(super) fn escape_comment(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.citations.editor.is_none() {
            return false;
        }
        if self.composer.focus_handle(cx).is_focused(window) {
            self.finish_comment(cx);
        } else {
            self.cancel_comment(window, cx);
        }
        true
    }

    /// The panel goes with its chip: deleted, sent, or left in another thread's draft.
    fn sync_comment_editor(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.citations.editor else {
            return;
        };
        let here = self
            .composer
            .read(cx)
            .tokens()
            .iter()
            .any(|span| span.token().id() == &editor.chip);
        if !here {
            self.close_comment_editor();
        }
    }

    /// The quote of the open chip and its comment, above the text field.
    pub(super) fn render_comment_editor(
        &self,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let editor = self.citations.editor.as_ref()?;
        let too_long = self.comment_too_long(cx);
        let source = editor.original.clone();
        Some(
            div()
                .id("citation-editor")
                .test_support()
                .role(Role::Group)
                .aria_label("Cited response")
                .flex()
                .flex_col()
                .gap_2()
                .px_2()
                .pt_2()
                .child(quote_block("citation-quote", &source.text, tokens))
                .child(
                    Textarea::new(&editor.comment)
                        .small()
                        .aria_label("Comment on selected text"),
                )
                .when(too_long, |d| {
                    d.child(
                        div()
                            .id("citation-comment-error")
                            .test_support()
                            .role(Role::Alert)
                            .text_xs()
                            .text_color(tokens.error_foreground)
                            .aria_label(COMMENT_TOO_LONG)
                            .child(COMMENT_TOO_LONG),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            Button::new("citation-source")
                                .ghost()
                                .xsmall()
                                .label("Go to source")
                                .accessibility_label("Go to the cited response")
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.go_to_citation(&source, window, cx)
                                })),
                        )
                        .child(div().flex_1())
                        .child(
                            Button::new("citation-cancel")
                                .ghost()
                                .xsmall()
                                .label("Cancel")
                                .accessibility_label(if editor.inserted.is_some() {
                                    "Cancel and remove the citation"
                                } else {
                                    "Cancel comment changes"
                                })
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.cancel_comment(window, cx)
                                })),
                        )
                        .child(
                            Button::new("citation-save")
                                .primary()
                                .xsmall()
                                .label("Save")
                                .accessibility_label("Save comment")
                                .disabled(too_long)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    if this.finish_comment(cx) {
                                        this.composer.focus_handle(cx).focus(window, cx);
                                    }
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    // ---- sent quotes -------------------------------------------------------------------------

    /// The chips of the responses a sent message quotes; each opens the quote it saved.
    pub(super) fn render_message_citations(
        &mut self,
        message: &ItemId,
        text: &str,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let quotes = collect(text);
        if quotes.is_empty() {
            return None;
        }
        let rows =
            quotes.into_iter().enumerate().map(|(ix, quote)| {
                let citation = quote.citation;
                let key = ItemId::new(format!("{}#quote-{ix}", message.as_str()));
                let open = self.state.is_expanded(&key);
                let label = citation.label();
                let toggle = key.clone();
                div()
                    .flex()
                    .flex_col()
                    .items_end()
                    .max_w_full()
                    .gap_1()
                    .child(message_chip(
                        format!("citation-chip-{}", key.as_str()),
                        quote_icon(),
                        &label,
                        format!(
                            "Cited response: {label}, {} quote",
                            if open { "hide" } else { "show" }
                        ),
                        open,
                        tokens,
                        cx.listener(move |this, _, _, cx| {
                            this.state.toggle_item_expanded(&toggle);
                            cx.notify();
                        }),
                    ))
                    .when(open, |d| {
                        let source = citation.clone();
                        d.child(
                            div()
                                .flex()
                                .flex_col()
                                .items_start()
                                .gap_2()
                                .max_w_full()
                                .p_2()
                                .rounded_md()
                                .border_1()
                                .border_color(tokens.border)
                                .bg(tokens.card)
                                .child(quote_block(
                                    SharedString::from(format!("citation-quote-{}", key.as_str())),
                                    &citation.text,
                                    tokens,
                                ))
                                .when_some(citation.comment.clone(), |d, comment| {
                                    d.child(
                                        div()
                                            .id(SharedString::from(format!(
                                                "citation-comment-{}",
                                                key.as_str()
                                            )))
                                            .role(Role::Paragraph)
                                            .aria_label(format!("Comment: {comment}"))
                                            .text_sm()
                                            .child(comment),
                                    )
                                })
                                .child(
                                    Button::new(SharedString::from(format!(
                                        "citation-source-{}",
                                        key.as_str()
                                    )))
                                    .ghost()
                                    .xsmall()
                                    .label("Go to source")
                                    .accessibility_label("Go to the cited response")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.go_to_citation(&source, window, cx)
                                    })),
                                ),
                        )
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

    // ---- going to the source -----------------------------------------------------------------

    fn go_to_citation(
        &mut self,
        citation: &AssistantCitation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.citations.arriving = None;
        let outcome = self.state.open_citation(citation, chrono::Utc::now());
        if self.state.citation_notice().is_none() {
            self.activate_file_tab(&TabId::Chat, cx);
        }
        self.follow_selection(outcome, window, cx);
    }

    /// Takes the quote being opened as far as it can go now.
    pub(super) fn step_citation(&mut self) {
        match self.state.step_citation() {
            CitationStep::Wait => {}
            CitationStep::Load(command) => self.backend.execute(command),
            CitationStep::Show { item, citation } => {
                let Some(row) = self.reveal_item(item) else {
                    return;
                };
                self.transcript.set_follow_mode(FollowMode::Normal);
                self.transcript.scroll_to_reveal_item(row);
                self.citations.arriving = Some((ItemId::new(&*citation.message_id), citation));
            }
        }
    }

    /// Lights up the quoted words of a response just opened, once its text is parsed.
    fn light_up_arrival(&mut self, cx: &mut Context<Self>) {
        let Some((item, citation)) = self.citations.arriving.clone() else {
            return;
        };
        let kind = self
            .list_thread
            .as_ref()
            .and_then(|thread| self.state.transcript(thread).get(&item))
            .map(|item| item.kind.clone());
        let Some((kind, markdown)) = kind
            .as_ref()
            .and_then(|kind| Some((kind, response_markdown(kind)?)))
        else {
            self.citations.arriving = None;
            return;
        };
        let source = self.response_source(&item, markdown);
        let text = self.response_text(&item, &source, cx);
        let rendered = text.read(cx).rendered_text();
        if rendered.source() != source.as_ref() {
            return; // Its parse tells us when it is done.
        }
        self.citations.arriving = None;
        let (offset, quotable) = quotable_text(kind, rendered.as_str());
        let Some(found) = citation.find_in(quotable) else {
            self.state.citation_text_changed(&citation);
            return;
        };
        let range = found.start + offset..found.end + offset;
        let color = cx.tokens().warning.opacity(0.4);
        if let Some((before, _)) = self.citations.lit.take() {
            before
                .update(cx, |text, cx| text.clear_range_highlights(cx))
                .ok();
        }
        text.update(cx, |text, cx| {
            let lit = text.set_range_highlights([RangeHighlight::new(range.clone(), color)], cx);
            if let Err(error) = lit.and_then(|()| text.reveal_range(range, cx)) {
                tracing::warn!(%error, "could not light up a cited response");
            }
        });
        let lit = text.downgrade();
        let put_out = cx.spawn(async move |_, cx| {
            cx.background_executor().timer(HIGHLIGHT_TIME).await;
            lit.update(cx, |text, cx| text.clear_range_highlights(cx))
                .ok();
        });
        self.citations.lit = Some((text.downgrade(), put_out));
    }

    /// Why a quote could not be shown at its source, with the words it saved.
    pub(super) fn render_citation_notice(
        &self,
        tokens: &Tokens,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let notice = self.state.citation_notice()?;
        Some(
            div()
                .id("citation-notice")
                .test_support()
                .role(Role::Alert)
                .aria_label(format!("{}. {}", notice.title, notice.detail))
                .flex()
                .flex_none()
                .items_start()
                .gap_2()
                .mx_4()
                .my_2()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(tokens.border)
                .bg(tokens.popover)
                .text_sm()
                .child(quote_icon().small().flex_none())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(div().font_weight(FontWeight::SEMIBOLD).child(notice.title))
                        .child(
                            div()
                                .text_xs()
                                .text_color(tokens.muted_foreground)
                                .child(notice.detail),
                        )
                        .child(quote_block("citation-notice-quote", &notice.quote, tokens)),
                )
                .child(
                    Button::new("citation-notice-dismiss")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .accessibility_label("Dismiss citation notice")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.dismiss_citation_notice();
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }
}

/// Saved words, set off as a quotation. A long one scrolls.
fn quote_block(id: impl Into<ElementId>, text: &str, tokens: &Tokens) -> impl IntoElement {
    div()
        .id(id)
        .test_support()
        // Plain text is not in the accessibility tree by itself.
        .role(Role::Blockquote)
        .aria_label(format!("Quote: {text}"))
        .max_w_full()
        .max_h(px(160.))
        .overflow_y_scroll()
        .pl_2()
        .border_l_2()
        .border_color(tokens.border)
        .text_sm()
        .text_color(tokens.muted_foreground)
        .child(text.to_owned())
}

/// Where the selected `words` are in the `rendered` text. `mapped` is where the selection's
/// Markdown says; it can take in a little more than was selected, or be unknown.
fn selected_range(
    rendered: &str,
    words: &str,
    mapped: Option<Range<usize>>,
) -> Option<Range<usize>> {
    // Every place, overlapping ones too: "ha ha" is twice in "ha ha ha".
    let mut found = rendered
        .char_indices()
        .filter(|(at, _)| rendered[*at..].starts_with(words))
        .map(|(at, _)| at..at + words.len());
    match mapped {
        Some(mapped) => found
            .filter(|range| range.start < mapped.end && mapped.start < range.end)
            .min_by_key(|range| {
                range.start.abs_diff(mapped.start) + range.end.abs_diff(mapped.end)
            }),
        // Without a position, only words that are there once can be told apart.
        None => found.next().filter(|_| found.next().is_none()),
    }
}

//! The composer's suggestion popup in the UI: `@` files, `/` commands and skills, `$` skills, and
//! the inline chips a picked file becomes. The rules and state are `model::composer_menu` and
//! `model::composer_state`; this is its view and its keys.
//!
//! The popup follows the text field: every frame the view asks the model what the word under the
//! caret offers (a no-op unless the text or caret moved), so arrow keys and clicks that move the
//! caret close or change it without a field event of their own.

use std::time::Duration;

use gpui_kit::assets::IconName as FileIcon;
use gpui_kit::component::input::{InlineToken, InputContent, InputToken};
use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::Workspace;
use super::citations::{chip_label, citation_token, is_citation_chip, quote_icon};
use super::context_chips::excerpt_icon;
use super::files::file_icon;
use super::{ComposerMenuAccept, ComposerMenuDismiss, ComposerMenuNext, ComposerMenuPrevious};
use crate::model::composer_menu::TriggerKind;
use crate::model::composer_menu::{MenuItem, append_mention, basename, find_mentions};
use crate::model::files::icon_kind;
use crate::model::{Command, ComposerTarget, IconKind, MenuAccept, TabId};
use crate::theme::{ActiveTokens as _, Tokens};

/// How many rows show before the list scrolls.
const VISIBLE_ROWS: f32 = 8.;
const ROW_HEIGHT: f32 = 30.;
/// How long a `@` query rests before it is searched: one search per keystroke would list the
/// whole workspace each time.
const SEARCH_DELAY: Duration = Duration::from_millis(90);

/// The message's text with its file mentions marked as chips (atomic units of the field).
pub(super) fn content_with_mentions(text: &str) -> InputContent {
    let mut content = InputContent::new(text.to_owned());
    let mut tokens: Vec<(std::ops::Range<usize>, InlineToken)> = find_mentions(text)
        .into_iter()
        .map(|mention| {
            let source = text[mention.range.clone()].to_owned();
            let token =
                InlineToken::new(mention.path.clone(), source).with_label(basename(&mention.path));
            (mention.range, token)
        })
        .collect();
    // An excerpt is a chip too; its token is named by the link's destination.
    tokens.extend(
        crate::model::composer_context::excerpt_links(text)
            .into_iter()
            .map(|link| {
                let token = InlineToken::new(
                    kiln_protocol::composer_context::href(&link.kind, &link.context_id),
                    text[link.range.clone()].to_owned(),
                )
                .with_label(link.label);
                (link.range, token)
            }),
    );
    tokens.extend(
        kiln_protocol::assistant_citation::collect(text)
            .into_iter()
            .map(|quote| (quote.range, citation_token(&quote.citation))),
    );
    tokens.sort_by_key(|(range, _)| range.start);
    for (range, token) in tokens {
        if let Ok(next) = content.clone().with_token(range, token) {
            content = next;
        }
    }
    content
}

/// How a mention chip looks in the field: the file's icon and name.
pub(super) fn mention_chip(
    context: &gpui_kit::component::input::InlineTokenContext,
    cx: &App,
) -> AnyElement {
    let tokens = *cx.tokens();
    if is_citation_chip(context.token()) {
        return citation_chip(context, &tokens);
    }
    let path = context.token().id().to_string();
    if let Some((kind, _)) = kiln_protocol::composer_context::parse_href(&path) {
        return InputToken::new(context)
            .icon(excerpt_icon(&kind).text_color(tokens.muted_foreground))
            .into_any_element();
    }
    let (icon, color) = file_icon(icon_kind(&path), false, &tokens);
    InputToken::new(context)
        .icon(icon.text_color(color))
        .into_any_element()
}

/// A quote's chip. Its accessible name says what it is, which [`InputToken`] would show as well.
fn citation_chip(
    context: &gpui_kit::component::input::InlineTokenContext,
    tokens: &Tokens,
) -> AnyElement {
    div()
        .id("composer-citation-chip")
        .test_support()
        .flex()
        .items_center()
        .gap_1()
        .px_1()
        .h(context.line_height())
        .max_w(context.available_width().min(px(320.)))
        .rounded_md()
        .border_1()
        .border_color(if context.is_selected() {
            tokens.primary
        } else {
            tokens.border
        })
        .bg(tokens.muted)
        .child(
            quote_icon()
                .size_3()
                .flex_none()
                .text_color(tokens.muted_foreground),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .child(chip_label(context.token())),
        )
        .into_any_element()
}

impl Workspace {
    /// Replaces the composer's text, drawing its file mentions as chips.
    pub(super) fn set_composer_text(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let content = content_with_mentions(text);
        self.composer
            .update(cx, |composer, cx| composer.set_value(content, window, cx));
    }

    /// The Files tree's "Add to chat": appends a mention of the workspace-relative `path` to the
    /// open composer's draft (the same link a `@` pick writes), brings the chat forward and
    /// focuses the composer. With no thread or draft open, or a question waiting, it says so.
    pub(super) fn add_path_to_chat(
        &mut self,
        path: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.state.composer_target(), ComposerTarget::Nothing) {
            self.info = Some("Open a thread to add files to its chat".to_owned());
            cx.notify();
            return;
        }
        if self.refuse_without_composer(cx) {
            return;
        }
        if self.state.pending_question().is_some() {
            self.info = Some(super::context_chips::QUESTION_PENDING.to_owned());
            cx.notify();
            return;
        }
        let draft = self.composer.read(cx).value().to_string();
        let added = append_mention(&draft, path);
        self.set_composer_text(&added.text, window, cx);
        self.activate_file_tab(&TabId::Chat, cx);
        self.composer.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    /// Shows, updates or closes the popup to match the text and caret as they are now.
    pub(super) fn sync_composer_menu(&mut self, cx: &mut Context<Self>) {
        let (text, cursor) = {
            let composer = self.composer.read(cx);
            (composer.value().to_string(), composer.cursor())
        };
        let key = (self.state.composer_target(), text, cursor);
        if self.menu_synced.as_ref() == Some(&key) {
            return;
        }
        let commands = self.state.composer_text_changed(&key.1, key.2);
        self.menu_synced = Some(key);
        for command in commands {
            match command {
                Command::SearchEntries { .. } => self.search_entries(command, cx),
                command => self.backend.execute(command),
            }
        }
    }

    /// Sends a `@` search: at once for the first (empty) query, after a short rest for the
    /// rest, so a word typed quickly is searched once.
    fn search_entries(&mut self, command: Command, cx: &mut Context<Self>) {
        let immediate =
            matches!(&command, Command::SearchEntries { query, .. } if query.is_empty());
        if immediate {
            self.menu_search = None;
            self.backend.execute(command);
            return;
        }
        self.menu_search = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SEARCH_DELAY).await;
            this.update(cx, |this, _| this.backend.execute(command))
                .ok();
        }));
    }

    pub(super) fn composer_menu_next(
        &mut self,
        _: &ComposerMenuNext,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_menu_highlight(1, cx);
    }

    pub(super) fn composer_menu_previous(
        &mut self,
        _: &ComposerMenuPrevious,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_menu_highlight(-1, cx);
    }

    pub(super) fn composer_menu_accept(
        &mut self,
        _: &ComposerMenuAccept,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.accept_menu_item(None, window, cx);
    }

    pub(super) fn composer_menu_dismiss(
        &mut self,
        _: &ComposerMenuDismiss,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.state.close_composer_menu();
        cx.notify();
    }

    fn move_menu_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.state.move_menu_highlight(delta);
        if let Some(menu) = self.state.composer_menu() {
            self.menu_scroll.scroll_to_item(menu.highlighted);
        }
        cx.notify();
    }

    /// Whether Enter picks a row (rather than sending): the popup is open and has rows.
    pub(super) fn composer_menu_takes_enter(&self) -> bool {
        self.state
            .composer_menu()
            .is_some_and(|menu| !menu.items.is_empty())
    }

    /// Picks a row (the highlighted one when `index` is `None`) and writes it into the text.
    pub(super) fn accept_menu_item(
        &mut self,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let text = self.composer.read(cx).value().to_string();
        let Some(accept) = self.state.accept_menu_item(index, &text) else {
            return;
        };
        match accept {
            MenuAccept::Replace {
                range,
                text: replacement,
                mention,
            } => self.composer.update(cx, |composer, cx| {
                match mention.and_then(|m| {
                    find_mentions(&replacement[m.clone()])
                        .into_iter()
                        .next()
                        .map(|f| (m, f))
                }) {
                    Some((mention, found)) => {
                        let token = InlineToken::new(
                            found.path.clone(),
                            replacement[mention.clone()].to_owned(),
                        )
                        .with_label(basename(&found.path));
                        // The link becomes a chip; what follows it (a space) is plain text.
                        if composer
                            .replace_range_with_token(range.clone(), token, window, cx)
                            .is_ok()
                        {
                            composer.insert(replacement[mention.end..].to_owned(), window, cx);
                        } else {
                            composer.set_selected_range(range, cx);
                            composer.replace(replacement, window, cx);
                        }
                    }
                    None => {
                        composer.set_selected_range(range, cx);
                        composer.replace(replacement, window, cx);
                    }
                }
            }),
            MenuAccept::OpenModels { range } => {
                self.composer.update(cx, |composer, cx| {
                    composer.set_selected_range(range, cx);
                    composer.replace("", window, cx);
                });
                let value = self.composer.read(cx).value().to_string();
                self.state.set_draft(value);
                self.menu_synced = None;
                self.open_model_picker(super::model_picker::PickerTarget::Composer, window, cx);
                return;
            }
            MenuAccept::PickModel { instance_id, slug } => {
                self.pick_composer_model(&instance_id, &slug, cx);
            }
        }
        let value = self.composer.read(cx).value().to_string();
        self.state.set_draft(value);
        self.menu_synced = None;
        // Picking `/usage-limits` runs it at once, as T3 does, rather than leaving a prompt.
        if self.state.take_usage_command() {
            self.refresh_opened_usage_strip();
            self.set_composer_text("", window, cx);
        }
        cx.notify();
    }

    /// The popup above the composer, or nothing when it is closed.
    pub(super) fn render_composer_menu(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.state.composer_menu()?.clone();
        let tokens = *cx.tokens();
        let rows: Vec<AnyElement> = menu
            .items
            .iter()
            .enumerate()
            .map(|(ix, item)| menu_row(ix, item, ix == menu.highlighted, &tokens, cx))
            .collect();
        let empty = rows.is_empty();
        let heading = match menu.kind() {
            Some(TriggerKind::Path) => "Files",
            Some(TriggerKind::Skill) => "Skills",
            Some(TriggerKind::Slash) => "Commands",
            None => "Models",
        };
        let card = div()
            .id("composer-menu")
            .test_support()
            .occlude()
            .flex()
            .flex_col()
            .w_full()
            .mb_1()
            .p_1()
            .rounded_xl()
            .border_1()
            .border_color(tokens.border)
            .bg(tokens.popover)
            .shadow_lg()
            .child(
                div()
                    .px_2()
                    .py_1()
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(tokens.muted_foreground)
                    .child(heading),
            )
            .child(
                div()
                    .id("composer-menu-list")
                    .flex()
                    .flex_col()
                    .max_h(px(VISIBLE_ROWS * ROW_HEIGHT))
                    .overflow_y_scroll()
                    .track_scroll(&self.menu_scroll)
                    .children(rows)
                    .when(empty, |d| {
                        d.child(
                            div()
                                .id("composer-menu-empty")
                                .test_support()
                                .px_2()
                                .py_2()
                                .text_sm()
                                .text_color(tokens.muted_foreground)
                                .child(menu.empty_message()),
                        )
                    }),
            );
        // Sits on the composer's top edge and grows upward over the conversation.
        Some(
            deferred(
                div()
                    .absolute()
                    .bottom(relative(1.))
                    .left_0()
                    .right_0()
                    .child(card),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }
}

fn menu_row(
    ix: usize,
    item: &MenuItem,
    highlighted: bool,
    tokens: &Tokens,
    cx: &mut Context<Workspace>,
) -> AnyElement {
    let (icon, color): (Icon, Hsla) = match item {
        MenuItem::Path { path, directory } => {
            let kind = if *directory {
                IconKind::Folder
            } else {
                icon_kind(path)
            };
            file_icon(kind, false, tokens)
        }
        MenuItem::BuiltIn { .. } | MenuItem::Command { .. } => {
            (Icon::new(FileIcon::Slash).xsmall(), tokens.primary)
        }
        MenuItem::Skill { .. } => (
            Icon::new(FileIcon::Sparkles).xsmall(),
            tokens.warning_foreground,
        ),
        MenuItem::Model { selected, .. } => (
            Icon::new(if *selected {
                IconName::Check
            } else {
                IconName::Bot
            })
            .xsmall(),
            tokens.muted_foreground,
        ),
    };
    div()
        .id(SharedString::from(format!("composer-menu-row-{ix}")))
        .test_support()
        .flex()
        .items_center()
        .gap_2()
        .flex_none()
        .h(px(ROW_HEIGHT))
        .px_2()
        .rounded_md()
        .cursor_pointer()
        .text_sm()
        .when(highlighted, |d| d.bg(tokens.accent))
        .child(icon.text_color(color).flex_none())
        .child(
            div()
                .flex_none()
                .max_w(px(280.))
                .truncate()
                .child(item.label()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_xs()
                .text_color(tokens.muted_foreground)
                .child(item.description()),
        )
        .on_mouse_move(cx.listener(move |this, _: &MouseMoveEvent, _, cx| {
            if this
                .state
                .composer_menu()
                .is_some_and(|m| m.highlighted != ix)
            {
                this.state.set_menu_highlight(ix);
                cx.notify();
            }
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.accept_menu_item(Some(ix), window, cx);
            }),
        )
        .into_any_element()
}

//! The enlarged view of an image a sent message carries (ticket IMG1): a dark overlay over the
//! whole window with the image contained and never scaled up, its name and place underneath,
//! arrows between a message's images, and a close button. The state is `model::image_viewer`.

use std::io::Cursor;

use gpui_kit::assets::IconName as FileIcon;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::{Icon, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use super::sidebar::TITLEBAR_HEIGHT;
use super::{NextImage, PreviousImage, ViewerFocusNext, ViewerFocusPrevious, Workspace};
use crate::model::{ImageState, ImageView, ItemId};
use crate::theme::ActiveTokens as _;

/// Room the image leaves for the arrows (each side), the title strip and close button (top),
/// and the caption (bottom).
const MARGIN_SIDE: f32 = 88.;
const MARGIN_TOP: f32 = TITLEBAR_HEIGHT + 8.;
const MARGIN_BOTTOM: f32 = 72.;
/// The card shown while an image loads or has failed.
const CARD: (f32, f32) = (360., 200.);

/// The focusable controls of the viewer, in tab order.
pub(super) struct ViewerFocus {
    pub(super) close: FocusHandle,
    pub(super) previous: FocusHandle,
    pub(super) next: FocusHandle,
    pub(super) retry: FocusHandle,
}

impl ViewerFocus {
    pub(super) fn new(cx: &mut App) -> Self {
        Self {
            close: cx.focus_handle().tab_stop(true),
            previous: cx.focus_handle().tab_stop(true),
            next: cx.focus_handle().tab_stop(true),
            retry: cx.focus_handle().tab_stop(true),
        }
    }
}

/// The size to draw an image of `natural` pixels in `available`: scaled down to fit, never up.
pub(super) fn fit(natural: (f32, f32), available: (f32, f32)) -> (f32, f32) {
    let scale = (available.0 / natural.0)
        .min(available.1 / natural.1)
        .min(1.0);
    (natural.0 * scale, natural.1 * scale)
}

/// The pixel size of an image's bytes, or `None` when they are not an image we can draw.
fn natural_size(bytes: &[u8]) -> Option<(f32, f32)> {
    let reader = image::ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let (width, height) = reader.into_dimensions().ok()?;
    (width > 0 && height > 0).then_some((width as f32, height as f32))
}

impl Workspace {
    /// Opens the `position`th image of a message of the open thread.
    pub(super) fn open_image(
        &mut self,
        message: &ItemId,
        position: usize,
        by_keyboard: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A click takes focus to the thumbnail, so the place to return to is the composer. A
        // key press on a focused thumbnail returns there.
        let before = by_keyboard.then(|| window.focused(cx)).flatten();
        self.state.open_image(message, position);
        if self.state.image_view().is_some() {
            self.viewer_return_focus = Some(before);
            self.viewer_focus.close.focus(window, cx);
        }
        cx.notify();
    }

    /// Scripted setups and screenshots: opens the Nth image of the last message that has images.
    pub fn open_image_for_screenshot(
        &mut self,
        position: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let message = self.state.selected().and_then(|thread| {
            self.state
                .transcript(thread)
                .items()
                .iter()
                .rev()
                .find(|item| {
                    matches!(&item.kind, crate::model::ItemKind::UserMessage { attachments, .. }
                        if attachments.iter().any(|a| a.kind == crate::model::AttachmentKind::Image))
                })
                .map(|item| item.id.clone())
        });
        if let Some(message) = message {
            self.open_image(&message, position, false, window, cx);
        }
    }

    pub(super) fn image_viewer_open(&self) -> bool {
        self.viewer_return_focus.is_some()
    }

    /// Closes the viewer and gives focus back to what had it.
    pub(super) fn close_image_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.close_image();
        if let Some(before) = self.viewer_return_focus.take() {
            match before {
                Some(handle) => handle.focus(window, cx),
                None => self.composer.focus_handle(cx).focus(window, cx),
            }
        }
        cx.notify();
    }

    /// Before drawing: closes the viewer when what it shows has gone (another thread, a rewound
    /// message) or another dialog has opened.
    pub(super) fn sync_image_viewer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.image_viewer_open()
            && (self.state.image_view().is_none()
                || self.other_dialog_open()
                || self.palette.is_some())
        {
            self.close_image_viewer(window, cx);
        }
    }

    pub(super) fn step_image(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.state.step_image(delta);
        cx.notify();
    }

    pub(super) fn previous_image(
        &mut self,
        _: &PreviousImage,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.step_image(-1, cx);
    }

    pub(super) fn next_image(&mut self, _: &NextImage, _: &mut Window, cx: &mut Context<Self>) {
        self.step_image(1, cx);
    }

    pub(super) fn retry_image(&mut self, cx: &mut Context<Self>) {
        if let Some(load) = self.state.retry_image() {
            self.backend.execute(load);
        }
        cx.notify();
    }

    /// Tab and Shift-Tab stay among the viewer's own controls.
    fn viewer_tab(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.state.image_view() else {
            return;
        };
        let focus = &self.viewer_focus;
        let mut order = vec![&focus.close];
        if view.count > 1 {
            order.push(&focus.previous);
            order.push(&focus.next);
        }
        if matches!(view.state, ImageState::Failed(_)) {
            order.push(&focus.retry);
        }
        let current = order.iter().position(|h| h.is_focused(window));
        let next = match current {
            Some(ix) => (ix as isize + delta).rem_euclid(order.len() as isize) as usize,
            None => 0,
        };
        order[next].clone().focus(window, cx);
    }

    pub(super) fn viewer_focus_next(
        &mut self,
        _: &ViewerFocusNext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.viewer_tab(1, window, cx);
    }

    pub(super) fn viewer_focus_previous(
        &mut self,
        _: &ViewerFocusPrevious,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.viewer_tab(-1, window, cx);
    }

    pub(super) fn render_image_viewer(
        &mut self,
        view: ImageView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tokens = *cx.tokens();
        let viewport = window.viewport_size();
        let available = (
            (f32::from(viewport.width) - 2. * MARGIN_SIDE).max(80.),
            (f32::from(viewport.height) - MARGIN_TOP - MARGIN_BOTTOM).max(80.),
        );
        let caption = if view.count > 1 {
            format!("{} ({}/{})", view.name, view.position + 1, view.count)
        } else {
            view.name.clone()
        };
        let white_text = white();
        let card = |title: String, detail: Option<String>, retry: bool, cx: &mut Context<Self>| {
            div()
                .id("image-viewer-card")
                .test_support()
                .role(Role::Group)
                .aria_label(format!("{title}: {}", view.name))
                .w(px(CARD.0))
                .h(px(CARD.1))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .p_4()
                .rounded_lg()
                .border_1()
                .border_color(tokens.border)
                .bg(tokens.popover)
                .text_color(tokens.foreground)
                .text_sm()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .child(Icon::new(FileIcon::FileImage))
                .child(div().max_w_full().truncate().child(view.name.clone()))
                .child(title)
                .children(
                    detail.map(|d| div().text_xs().text_color(tokens.muted_foreground).child(d)),
                )
                .when(retry, |d| {
                    d.child(
                        Button::new("image-viewer-retry")
                            .outline()
                            .small()
                            .label("Retry")
                            .accessibility_label("Retry loading image")
                            .track_focus(&self.viewer_focus.retry)
                            .tab_stop(true)
                            .on_click(cx.listener(|this, _, _, cx| this.retry_image(cx))),
                    )
                })
                .into_any_element()
        };
        let body = match &view.state {
            ImageState::Loading => card("Loading…".into(), None, false, cx),
            ImageState::Failed(error) => card(
                "Could not load this image".into(),
                Some(error.clone()),
                true,
                cx,
            ),
            ImageState::Ready { bytes, mime_type } => match natural_size(bytes) {
                None => card("This image can't be displayed".into(), None, false, cx),
                Some(natural) => {
                    let key = format!("viewer:{}", view.id);
                    let image = self.image_for(&key, mime_type, bytes);
                    let (width, height) = fit(natural, available);
                    div()
                        .id("image-viewer-image")
                        .test_support()
                        .w(px(width))
                        .h(px(height))
                        .flex_none()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(
                            img(ImageSource::Image(image))
                                .size_full()
                                .object_fit(ObjectFit::Contain),
                        )
                        .into_any_element()
                }
            },
        };
        let arrow = |id: &'static str,
                     label: &'static str,
                     icon: FileIcon,
                     focus: &FocusHandle,
                     delta: isize,
                     cx: &mut Context<Self>| {
            Button::new(id)
                .ghost()
                .icon(Icon::new(icon).text_color(white()))
                .accessibility_label(label)
                .tooltip(label)
                .track_focus(focus)
                .tab_stop(true)
                .on_click(cx.listener(move |this, _, _, cx| this.step_image(delta, cx)))
        };
        let multiple = view.count > 1;
        // Level with the image's middle; a box the size of the button, so the dark area beside it
        // still closes the viewer.
        let arrow_top = px((f32::from(viewport.height) - 28.) / 2.);
        div()
            .id("image-viewer")
            .test_support()
            .role(Role::Dialog)
            .aria_label("Expanded image preview")
            .key_context("ImageViewer")
            .on_action(cx.listener(Self::previous_image))
            .on_action(cx.listener(Self::next_image))
            .on_action(cx.listener(Self::viewer_focus_next))
            .on_action(cx.listener(Self::viewer_focus_previous))
            .absolute()
            .inset_0()
            .occlude()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .bg(black().opacity(0.88))
            .text_color(white_text)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.close_image_viewer(window, cx)),
            )
            .child(body)
            .child(
                div()
                    .id("image-viewer-caption")
                    .test_support()
                    .role(Role::Label)
                    .aria_label(caption.clone())
                    .max_w(relative(0.8))
                    .truncate()
                    .text_sm()
                    .child(caption),
            )
            .child(
                div()
                    .absolute()
                    .top(px(TITLEBAR_HEIGHT))
                    .right_4()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        Button::new("image-viewer-close")
                            .ghost()
                            .icon(Icon::new(FileIcon::X).text_color(white()))
                            .accessibility_label("Close image preview")
                            .tooltip("Close image preview")
                            .track_focus(&self.viewer_focus.close)
                            .tab_stop(true)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_image_viewer(window, cx)
                            })),
                    ),
            )
            .when(multiple, |d| {
                d.child(
                    div()
                        .absolute()
                        .left_4()
                        .top(arrow_top)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(arrow(
                            "image-viewer-previous",
                            "Previous image",
                            FileIcon::ChevronLeft,
                            &self.viewer_focus.previous,
                            -1,
                            cx,
                        )),
                )
                .child(
                    div()
                        .absolute()
                        .right_4()
                        .top(arrow_top)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(arrow(
                            "image-viewer-next",
                            "Next image",
                            FileIcon::ChevronRight,
                            &self.viewer_focus.next,
                            1,
                            cx,
                        )),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::fit;

    #[test]
    fn an_image_is_scaled_down_to_fit_and_never_up() {
        assert_eq!(fit((100., 50.), (400., 400.)), (100., 50.));
        assert_eq!(fit((800., 400.), (400., 400.)), (400., 200.));
        assert_eq!(fit((400., 800.), (400., 400.)), (200., 400.));
    }
}

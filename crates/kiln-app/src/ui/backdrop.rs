//! The dimmed full-window backdrop every dialog sits on.
//!
//! It occludes: the scroll wheel, hover and clicks stop at it and never reach the app behind
//! (the conversation does not scroll under an open dialog).

use gpui_kit::*;

/// A dimmed full-window backdrop with `card` `top` from the window's top edge; clicking the
/// backdrop (outside the card, which stops its own mouse-downs) calls `close`.
pub(super) fn backdrop(
    id: &'static str,
    top: Pixels,
    card: impl IntoElement,
    close: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    dimmed(id, top, card)
        .on_mouse_down(MouseButton::Left, close)
        .test_support()
}

/// A backdrop a click does not close (the dialog has its own ways out).
pub(super) fn modal_backdrop(
    id: &'static str,
    top: Pixels,
    card: impl IntoElement,
) -> impl IntoElement {
    dimmed(id, top, card).test_support()
}

fn dimmed(id: &'static str, top: Pixels, card: impl IntoElement) -> Stateful<Div> {
    div()
        .id(id)
        .absolute()
        .inset_0()
        .occlude()
        .flex()
        .items_start()
        .justify_center()
        .pt(top)
        .bg(black().opacity(0.25))
        .child(card)
}

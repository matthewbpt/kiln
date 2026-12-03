//! Kiln desktop app: GPUI shell over a [`backend::Backend`], driven by the
//! pure [`model`] view-model.

pub mod assets;
pub mod backend;
pub mod client;
pub mod demo;
pub mod host;
pub mod icon;
pub mod launch;
pub mod model;
pub mod network;
pub mod notify;
pub mod terminal;
pub mod theme;
pub mod ui;

/// Initializes gpui-kit, key bindings and a default (light) theme. Call once
/// per `App` before opening a [`ui::Workspace`].
pub fn init(cx: &mut gpui_kit::App) {
    init_with_ui_font(theme::platform_ui_font(cx), cx);
}

/// [`init`] with the UI font chosen by the caller (`None`: GPUI's system font).
pub fn init_with_ui_font(ui_font: Option<gpui_kit::SharedString>, cx: &mut gpui_kit::App) {
    let seeded = ui_font.is_some();
    theme::init_mono_font(cx);
    theme::seed_ui_font(ui_font, cx);
    gpui_kit::init(cx);
    if seeded {
        theme::adopt_registered_themes(cx);
    }
    ui::bind_keys(cx);
    theme::apply(theme::Appearance::Light, cx);
}

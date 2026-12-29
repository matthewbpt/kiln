//! The window's title strips and controls on each platform.
//!
//! macOS draws its traffic lights and moves the window from areas marked
//! `WindowControlArea::Drag`. On Linux that marker does nothing: with client-side
//! decorations (GNOME on Wayland has no others) we draw minimise, maximise and close at the
//! top right, as T3 Code's round buttons, and the title strips move the window, zoom it on a
//! double-click and open the window menu on a right-click. When the window manager decorates
//! the window itself, we draw nothing and leave the strips alone. The shadow, border and
//! resize edges of a client-decorated window are gpui-kit's `Root` (its `window_border`).

use gpui_kit::component::{Icon, IconName, Sizable as _};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Bounds, Context, Decorations, Global, InteractiveElement, IntoElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, ParentElement as _, Pixels, StatefulInteractiveElement as _,
    Styled, TestSupportExt as _, TitlebarOptions, Window, WindowBackgroundAppearance, WindowBounds,
    WindowControlArea, WindowDecorations, WindowOptions, div, point, px, size,
};

use super::Workspace;
use super::keymap::Platform;
use super::sidebar::TITLEBAR_HEIGHT;
use crate::theme::Tokens;

/// Diameter of a window control.
const BUTTON_SIZE: f32 = 24.;
const BUTTON_GAP: f32 = 10.;
/// Space between the last control and the window's right edge.
const RIGHT_PADDING: f32 = 14.;
/// How much of the rightmost title strip the controls cover.
pub(super) const CONTROLS_WIDTH: f32 =
    3. * BUTTON_SIZE + 2. * BUTTON_GAP + RIGHT_PADDING + BUTTON_GAP;

/// The options of the app's main window: macOS's traffic lights over our title strips, and on
/// Linux our own title bar (see the module docs) unless `KILN_WINDOW_DECORATIONS=server` asks
/// for the window manager's.
pub fn main_window_options(bounds: Bounds<Pixels>) -> WindowOptions {
    let decorations = cfg!(target_os = "linux").then(|| {
        match kiln_server::env_var("KILN_WINDOW_DECORATIONS").as_deref() {
            Some("server") => WindowDecorations::Server,
            _ => WindowDecorations::Client,
        }
    });
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some("Kiln".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(16.), px(18.))),
        }),
        window_min_size: Some(size(px(720.), px(480.))),
        // Ties the window to `kiln.desktop` and its icon on Linux (ignored on macOS).
        app_id: Some(crate::icon::APP_ID.into()),
        window_decorations: decorations,
        // The shadow and rounded corners of our own frame are see-through.
        window_background: if decorations == Some(WindowDecorations::Client) {
            WindowBackgroundAppearance::Transparent
        } else {
            WindowBackgroundAppearance::Opaque
        },
        ..Default::default()
    }
}

/// Who draws the window's title bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Chrome {
    /// macOS: the native traffic lights over our title strips.
    #[default]
    Native,
    /// A Linux window manager's title bar and frame.
    Server,
    /// Ours: Linux with client-side decorations.
    Client,
}

impl Chrome {
    pub(super) fn new(platform: Platform, decorations: Decorations) -> Self {
        match (platform, decorations) {
            (Platform::Mac, _) => Self::Native,
            (Platform::Linux, Decorations::Server) => Self::Server,
            (Platform::Linux, Decorations::Client { .. }) => Self::Client,
        }
    }

    /// The window's chrome now (tests may pretend to be another platform).
    pub(super) fn of(window: &Window, cx: &App) -> Self {
        let platform = cx
            .try_global::<WindowPlatform>()
            .map_or_else(Platform::current, |p| p.0);
        Self::new(platform, window.window_decorations())
    }

    /// Whether we draw minimise, maximise and close ourselves.
    pub(super) fn draws_controls(self) -> bool {
        self == Self::Client
    }
}

/// The platform whose window chrome the app draws; the host's unless a test sets it.
struct WindowPlatform(Platform);

impl Global for WindowPlatform {}

/// Draws the window chrome of `platform` (tests draw Linux's on a Mac host).
pub fn set_window_platform(platform: Platform, cx: &mut App) {
    cx.set_global(WindowPlatform(platform));
}

/// Keeps a press on a control in a title strip from moving or zooming the window. (Only
/// where the strips do that, so focus on macOS moves as it always has.)
pub(super) fn claim_press<E: InteractiveElement>(element: E) -> E {
    element.on_mouse_down(MouseButton::Left, |_, window, cx| {
        if Chrome::of(window, cx) == Chrome::Client {
            window.prevent_default();
        }
    })
}

impl Workspace {
    /// Makes `strip` (a title strip) move the window: natively on macOS, and on Linux with
    /// our decorations by a press and drag, a double-click to maximise and a right-click for
    /// the window menu. Presses that a control in the strip claimed are left alone.
    pub(super) fn title_strip<E: InteractiveElement>(&self, strip: E, cx: &mut Context<Self>) -> E {
        let strip = strip.window_control_area(WindowControlArea::Drag);
        if self.chrome != Chrome::Client {
            return strip;
        }
        strip
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, _| {
                    if window.default_prevented() {
                        return;
                    }
                    if event.click_count == 2 {
                        window.zoom_window();
                    } else {
                        this.window_move_pending = true;
                    }
                }),
            )
            .on_mouse_down(MouseButton::Right, |event, window, _| {
                if !window.default_prevented() {
                    window.show_window_menu(event.position);
                }
            })
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, _| {
                if std::mem::take(&mut this.window_move_pending)
                    && event.pressed_button == Some(MouseButton::Left)
                {
                    window.start_window_move();
                }
            }))
    }

    /// The main column's title strip: a [`Self::title_strip`] that, when it is the window's
    /// rightmost, keeps its content clear of the window controls.
    pub(super) fn main_title_strip<E: InteractiveElement + Styled>(
        &self,
        strip: E,
        cx: &mut Context<Self>,
    ) -> E {
        let under_controls = self.chrome.draws_controls() && !self.right_panel_shown();
        let strip = self.title_strip(strip, cx);
        if under_controls {
            strip.pr(px(CONTROLS_WIDTH))
        } else {
            strip
        }
    }

    /// Minimise, maximise (or restore) and close, at the window's top right.
    pub(super) fn render_window_controls(
        &self,
        tokens: &Tokens,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement + use<>> {
        if !self.chrome.draws_controls() {
            return None;
        }
        let supported = window.window_controls();
        let maximized = window.is_maximized();
        let strip = div()
            .id("window-controls")
            .absolute()
            .top_0()
            .right_0()
            .h(px(TITLEBAR_HEIGHT))
            .flex()
            .items_center()
            .gap(px(BUTTON_GAP))
            .pl(px(BUTTON_GAP))
            .pr(px(RIGHT_PADDING))
            .when(supported.minimize, |d| {
                d.child(
                    control("window-minimize", IconName::WindowMinimize, tokens)
                        .on_click(|_, window, _| window.minimize_window()),
                )
            })
            .when(supported.maximize, |d| {
                d.child(
                    control(
                        "window-maximize",
                        if maximized {
                            IconName::WindowRestore
                        } else {
                            IconName::WindowMaximize
                        },
                        tokens,
                    )
                    .on_click(|_, window, _| window.zoom_window()),
                )
            })
            .child(
                control("window-close", IconName::WindowClose, tokens)
                    .on_click(cx.listener(|this, _, window, cx| this.quit(window, cx))),
            );
        Some(self.title_strip(strip, cx))
    }
}

/// A round window control in the style of T3 Code's (GNOME's) title bar buttons.
fn control(
    id: &'static str,
    icon: IconName,
    tokens: &Tokens,
) -> gpui_kit::base::ObservedElement<gpui_kit::Stateful<gpui_kit::Div>> {
    claim_press(
        div()
            .id(id)
            .test_support()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(px(BUTTON_SIZE))
            .rounded_full()
            .bg(tokens.foreground.opacity(0.08))
            .text_color(tokens.foreground)
            .hover(|s| s.bg(tokens.foreground.opacity(0.14)))
            .active(|s| s.bg(tokens.foreground.opacity(0.2)))
            .child(Icon::new(icon).xsmall()),
    )
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Bounds, Decorations, Tiling, point, px, size};

    use super::{Chrome, Platform, main_window_options};

    #[test]
    fn the_main_window_carries_the_desktop_entry_app_id() {
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(800.), px(600.)));
        let options = main_window_options(bounds);
        assert_eq!(options.app_id.as_deref(), Some("kiln"));
        assert!(
            crate::icon::DESKTOP_ENTRY
                .lines()
                .any(|line| line == "StartupWMClass=kiln")
        );
    }

    #[test]
    fn linux_draws_controls_only_when_the_window_is_client_decorated() {
        let client = Decorations::Client {
            tiling: Tiling::default(),
        };
        assert_eq!(Chrome::new(Platform::Linux, client), Chrome::Client);
        assert!(Chrome::new(Platform::Linux, client).draws_controls());
        assert_eq!(
            Chrome::new(Platform::Linux, Decorations::Server),
            Chrome::Server
        );
        assert!(!Chrome::new(Platform::Linux, Decorations::Server).draws_controls());
    }

    #[test]
    fn macos_keeps_its_native_title_bar() {
        for decorations in [
            Decorations::Server,
            Decorations::Client {
                tiling: Tiling::tiled(),
            },
        ] {
            assert_eq!(Chrome::new(Platform::Mac, decorations), Chrome::Native);
        }
    }
}

//! Theme tokens (light/dark), derived from T3's `apps/web/src/index.css`
//! (zinc/neutral palette, indigo primary), plus the glue that pushes them into
//! gpui-component's global theme and follows the system appearance.

use gpui_kit::component::{Theme, ThemeMode, ThemeRegistry};
use gpui_kit::{App, Global, Hsla, Window, WindowAppearance, rgb, rgba};

use crate::model::{ThemePreference, ThreadStatus};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Appearance {
    Light,
    Dark,
}

impl From<WindowAppearance> for Appearance {
    fn from(value: WindowAppearance) -> Self {
        match value {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => Self::Dark,
            WindowAppearance::Light | WindowAppearance::VibrantLight => Self::Light,
        }
    }
}

/// Semantic colors the app paints with. Names follow T3's CSS variables.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Tokens {
    pub appearance: Appearance,
    pub background: Hsla,
    pub foreground: Hsla,
    pub card: Hsla,
    pub popover: Hsla,
    pub primary: Hsla,
    pub primary_foreground: Hsla,
    pub muted: Hsla,
    pub muted_foreground: Hsla,
    pub accent: Hsla,
    pub border: Hsla,
    pub input: Hsla,
    pub message_surface: Hsla,
    pub code_background: Hsla,
    pub sidebar: Hsla,
    pub sidebar_foreground: Hsla,
    pub sidebar_muted_foreground: Hsla,
    pub sidebar_row_hover: Hsla,
    pub sidebar_row_selected: Hsla,
    pub success: Hsla,
    pub success_foreground: Hsla,
    pub warning: Hsla,
    pub warning_foreground: Hsla,
    pub warning_surface: Hsla,
    pub error: Hsla,
    pub error_foreground: Hsla,
    pub error_surface: Hsla,
    pub info: Hsla,
}

fn c(hex: u32) -> Hsla {
    rgb(hex).into()
}

fn ca(hex_rgba: u32) -> Hsla {
    rgba(hex_rgba).into()
}

impl Tokens {
    pub fn for_appearance(appearance: Appearance) -> Self {
        match appearance {
            Appearance::Light => Self::light(),
            Appearance::Dark => Self::dark(),
        }
    }

    pub fn light() -> Self {
        Self {
            appearance: Appearance::Light,
            background: c(0xfcfcfc), // zinc-25
            foreground: c(0x18181b), // zinc-900
            card: c(0xffffff),
            popover: c(0xffffff),
            primary: c(0x3156d8), // oklch(0.488 0.217 264)
            primary_foreground: c(0xffffff),
            muted: c(0xfafafa),            // zinc-50
            muted_foreground: c(0x71717a), // zinc-500
            accent: c(0xf4f4f5),           // zinc-100
            border: c(0xe4e4e7),           // zinc-200
            input: c(0xd4d4d8),            // zinc-300
            message_surface: c(0xebebed),
            code_background: c(0xfdfdfd),
            sidebar: c(0xfafafa),
            sidebar_foreground: c(0x18181b),
            sidebar_muted_foreground: c(0x71717a),
            sidebar_row_hover: c(0xf4f4f5),
            sidebar_row_selected: c(0xffffff),
            success: c(0x10b981),
            success_foreground: c(0x047857),
            warning: c(0xf59e0b),
            warning_foreground: c(0xb45309),
            warning_surface: ca(0xf59e0b14),
            error: c(0xef4444),
            error_foreground: c(0xb91c1c),
            error_surface: ca(0xef444414),
            info: c(0x3b82f6),
        }
    }

    pub fn dark() -> Self {
        Self {
            appearance: Appearance::Dark,
            background: c(0x000000),
            foreground: c(0xf5f5f5), // neutral-100
            card: c(0x111111),       // neutral-950 97% + white
            popover: c(0x111111),
            primary: c(0x4d6ff0), // oklch(0.571 0.21 264)
            primary_foreground: c(0xffffff),
            muted: ca(0xffffff08),
            muted_foreground: c(0xa3a3a3), // neutral-400
            accent: ca(0xffffff0a),
            border: ca(0xffffff14),
            input: ca(0xffffff1c),
            message_surface: c(0x1e1e1e),
            code_background: c(0x0f0f0f),
            sidebar: c(0x111111),
            sidebar_foreground: c(0xf5f5f5),
            sidebar_muted_foreground: c(0xa3a3a3),
            sidebar_row_hover: ca(0xffffff0a),
            sidebar_row_selected: ca(0xffffff12),
            success: c(0x10b981),
            success_foreground: c(0x34d399),
            warning: c(0xf59e0b),
            warning_foreground: c(0xfbbf24),
            warning_surface: ca(0xf59e0b29),
            error: c(0xf05656),
            error_foreground: c(0xf87171),
            error_surface: ca(0xef444429),
            info: c(0x3b82f6),
        }
    }

    /// The opaque equivalent of a sidebar row's hover or selected colour, to back controls laid
    /// over the row's text. The row's own colour is translucent in the dark theme.
    pub fn sidebar_row_backing(&self, selected: bool) -> Hsla {
        self.sidebar.blend(if selected {
            self.sidebar_row_selected
        } else {
            self.sidebar_row_hover
        })
    }

    /// Sidebar dot color; `None` means no dot (idle).
    pub fn status_color(&self, status: ThreadStatus) -> Option<Hsla> {
        match status {
            ThreadStatus::Running => Some(self.info),
            ThreadStatus::Waiting => Some(self.warning),
            ThreadStatus::Error => Some(self.error),
            ThreadStatus::Idle => None,
        }
    }
}

impl Global for Tokens {}

/// Accessor mirroring gpui-component's `cx.theme()`.
pub trait ActiveTokens {
    fn tokens(&self) -> &Tokens;
}

impl ActiveTokens for App {
    fn tokens(&self) -> &Tokens {
        self.global::<Tokens>()
    }
}

/// Installs the tokens for `appearance` and maps them onto gpui-component's
/// theme so its widgets (inputs, buttons, menus, scrollbars) match.
pub fn apply(appearance: Appearance, cx: &mut App) {
    let ui_font = platform_ui_font(cx);
    let tokens = Tokens::for_appearance(appearance);
    cx.set_global(tokens);
    Theme::change(
        match appearance {
            Appearance::Light => ThemeMode::Light,
            Appearance::Dark => ThemeMode::Dark,
        },
        None,
        cx,
    );
    Theme::update(cx, |theme| {
        let t = &tokens;
        if let Some(family) = &ui_font {
            theme.font_family = family.clone();
        }
        theme.background = t.background;
        theme.foreground = t.foreground;
        theme.border = t.border;
        theme.input = t.input;
        theme.ring = t.primary;
        theme.caret = t.foreground;
        theme.muted = t.muted;
        theme.muted_foreground = t.muted_foreground;
        theme.accent = t.accent;
        theme.accent_foreground = t.foreground;
        theme.popover = t.popover;
        theme.popover_foreground = t.foreground;
        theme.primary = t.primary;
        theme.primary_hover = t.primary.opacity(0.9);
        theme.primary_active = t.primary.opacity(0.8);
        theme.primary_foreground = t.primary_foreground;
        theme.button_primary = t.primary;
        theme.button_primary_hover = t.primary.opacity(0.9);
        theme.button_primary_active = t.primary.opacity(0.8);
        theme.button_primary_foreground = t.primary_foreground;
        theme.secondary = t.accent;
        theme.secondary_hover = t.sidebar_row_hover;
        theme.secondary_foreground = t.foreground;
        theme.sidebar = t.sidebar;
        theme.sidebar_foreground = t.sidebar_foreground;
        theme.sidebar_border = t.border;
        theme.list_hover = t.sidebar_row_hover;
        theme.list_active = t.sidebar_row_selected;
        theme.danger = t.error;
        theme.success = t.success;
        theme.warning = t.warning;
        theme.info = t.info;
        theme.link = t.primary;
        theme.radius = gpui_kit::px(8.);
        theme.radius_lg = gpui_kit::px(12.);
        // The frame of a window we decorate ourselves (Linux); macOS's corners are its own.
        theme.window_radius = gpui_kit::px(10.);
        theme.window_border = t.border;
        theme.font_size = gpui_kit::px(14.);
    });
}

/// Families to try for UI text off macOS, in order: the desktops' own, then common ones.
const UI_FONT_CANDIDATES: &[&str] = &[
    "Noto Sans",
    "Ubuntu",
    "Cantarell",
    "Adwaita Sans",
    "DejaVu Sans",
    "Liberation Sans",
    "Arial",
];

/// The first of [`UI_FONT_CANDIDATES`] that is installed.
pub fn pick_ui_font(installed: &[String]) -> Option<&'static str> {
    UI_FONT_CANDIDATES
        .iter()
        .copied()
        .find(|candidate| installed.iter().any(|name| name == candidate))
}

/// The family to draw UI text with off macOS: GPUI's virtual `.SystemUIFont` names a family
/// that most Linux desktops lack ("failed to load font .SystemUIFont"), so ask for a real
/// installed one. `None` on macOS (where it resolves) or when none of the candidates exist.
pub fn platform_ui_font(cx: &App) -> Option<gpui_kit::SharedString> {
    if cfg!(target_os = "macos") {
        return None;
    }
    pick_ui_font(installed_font_names(cx)).map(Into::into)
}

/// Every installed family, asked of the text system once.
fn installed_font_names(cx: &App) -> &'static [String] {
    static INSTALLED: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    INSTALLED.get_or_init(|| cx.text_system().all_font_names())
}

/// Monospace families to try off macOS, in order: the desktops' own, then common ones.
const MONO_FONT_CANDIDATES: &[&str] = &[
    "Adwaita Mono",
    "Ubuntu Sans Mono",
    "Ubuntu Mono",
    "JetBrains Mono",
    "Noto Sans Mono",
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Cascadia Mono",
    "Source Code Pro",
    "Fira Mono",
    "Hack",
    "Courier New",
];

/// What the terminal and code blocks ask for when none of [`MONO_FONT_CANDIDATES`] is
/// installed (GPUI then falls back to whatever it can find).
const MONO_FONT_FALLBACK: &str = "DejaVu Sans Mono";

/// The first of [`MONO_FONT_CANDIDATES`] that is installed.
pub fn pick_mono_font(installed: &[String]) -> Option<&'static str> {
    MONO_FONT_CANDIDATES
        .iter()
        .copied()
        .find(|candidate| installed.iter().any(|name| name == candidate))
}

static MONO_FONT: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();

/// Chooses the monospace family from the installed ones (once; the first call wins). Off macOS
/// only: macOS keeps Menlo. Call at startup, before [`mono_font`] is first used.
pub fn init_mono_font(cx: &App) {
    if cfg!(target_os = "macos") {
        return;
    }
    let _ = MONO_FONT.set(pick_mono_font(installed_font_names(cx)).unwrap_or(MONO_FONT_FALLBACK));
}

/// The monospace family for the terminal, code blocks and diffs.
pub fn mono_font() -> &'static str {
    if cfg!(target_os = "macos") {
        "Menlo"
    } else {
        MONO_FONT.get().copied().unwrap_or(MONO_FONT_FALLBACK)
    }
}

/// Makes gpui-component's theme start on `family` instead of `.SystemUIFont`, before
/// [`gpui_kit::init`] runs: its theme setup looks `.SystemUIFont` up while the theme still names
/// it, which is what logs the missing-font warning on Linux. Does nothing when there is no
/// family to use. Pair with [`adopt_registered_themes`] after init.
pub fn seed_ui_font(family: Option<gpui_kit::SharedString>, cx: &mut App) {
    let Some(family) = family.filter(|_| !cx.has_global::<Theme>()) else {
        return;
    };
    let mut theme = Theme::default();
    theme.font_family = family;
    cx.set_global(theme);
}

/// A theme seeded by [`seed_ui_font`] has no registered light and dark themes (the registry
/// did not exist yet): give it the defaults and load them.
pub fn adopt_registered_themes(cx: &mut App) {
    let (light, dark) = {
        let registry = ThemeRegistry::global(cx);
        (
            registry.default_light_theme().clone(),
            registry.default_dark_theme().clone(),
        )
    };
    let theme = Theme::global_mut(cx);
    theme.light_theme = light;
    theme.dark_theme = dark;
    let mode = theme.mode;
    Theme::change(mode, None, cx);
}

/// The user's theme choice, kept as a global so the system-appearance observer can honor it.
struct Choice(ThemePreference);

impl Global for Choice {}

pub fn preference(cx: &App) -> ThemePreference {
    cx.try_global::<Choice>().map_or_default(|c| c.0)
}

/// Applies a theme choice: a fixed light/dark, or the window's current appearance.
pub fn set_preference(preference: ThemePreference, window: &Window, cx: &mut App) {
    cx.set_global(Choice(preference));
    apply(resolve(preference, window.appearance().into()), cx);
}

/// The appearance a choice gives when the system is `system`.
pub fn resolve(preference: ThemePreference, system: Appearance) -> Appearance {
    match preference {
        ThemePreference::System => system,
        ThemePreference::Light => Appearance::Light,
        ThemePreference::Dark => Appearance::Dark,
    }
}

/// Applies the window's current appearance and re-applies on every system change (unless the
/// user picked a fixed theme).
pub fn follow_system_appearance(window: &mut Window, cx: &mut App) {
    apply(resolve(preference(cx), window.appearance().into()), cx);
    window
        .observe_window_appearance(|window, cx| {
            apply(resolve(preference(cx), window.appearance().into()), cx)
        })
        .detach();
}

/// `KILN_APPEARANCE=light|dark` forces an appearance (screenshots, testing).
pub fn forced_appearance() -> Option<Appearance> {
    match kiln_server::env_var("KILN_APPEARANCE")?.as_str() {
        "light" => Some(Appearance::Light),
        "dark" => Some(Appearance::Dark),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fixed_choice_overrides_the_system_appearance() {
        use Appearance::{Dark, Light};
        assert_eq!(resolve(ThemePreference::System, Dark), Dark);
        assert_eq!(resolve(ThemePreference::Light, Dark), Light);
        assert_eq!(resolve(ThemePreference::Dark, Light), Dark);
    }

    #[test]
    fn light_and_dark_differ_and_idle_has_no_dot() {
        let (l, d) = (Tokens::light(), Tokens::dark());
        assert_ne!(l.background, d.background);
        assert!(l.background.l > d.background.l);
        assert!(l.foreground.l < d.foreground.l);
        assert_eq!(l.status_color(ThreadStatus::Idle), None);
        assert_eq!(l.status_color(ThreadStatus::Error), Some(l.error));
    }

    #[test]
    fn the_backing_of_a_rows_controls_is_opaque_and_matches_the_row() {
        // (theme, selected, the row as seen on the sidebar)
        for (tokens, selected, seen) in [
            (Tokens::light(), false, [0xf4_u8, 0xf4, 0xf5]),
            (Tokens::light(), true, [0xff; 3]),
            // White at 0x0a/0xff and 0x12/0xff over #111111.
            (Tokens::dark(), false, [0x1a; 3]),
            (Tokens::dark(), true, [0x22; 3]),
        ] {
            let backing = tokens.sidebar_row_backing(selected);
            let case = format!("{:?}, selected: {selected}", tokens.appearance);
            assert_eq!(backing.a, 1., "{case}");
            let rgb = backing.to_rgb();
            let channels = [rgb.r, rgb.g, rgb.b].map(|c| (c * 255.).round() as u8);
            assert_eq!(channels, seen, "{case}");
        }
    }
}

#[cfg(test)]
mod font_tests {
    use super::{pick_mono_font, pick_ui_font};

    fn installed(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn the_first_installed_candidate_is_used() {
        assert_eq!(
            pick_ui_font(&installed(&["DejaVu Sans", "Noto Sans", "Ubuntu"])),
            Some("Noto Sans")
        );
        assert_eq!(
            pick_ui_font(&installed(&["Liberation Sans", "DejaVu Sans"])),
            Some("DejaVu Sans")
        );
    }

    #[test]
    fn the_first_installed_monospace_candidate_is_used() {
        assert_eq!(
            pick_mono_font(&installed(&["Liberation Mono", "DejaVu Sans Mono", "Hack"])),
            Some("DejaVu Sans Mono")
        );
        assert_eq!(
            pick_mono_font(&installed(&["Noto Sans Mono", "Ubuntu Mono"])),
            Some("Ubuntu Mono")
        );
        assert_eq!(
            pick_mono_font(&installed(&["Papyrus", "DejaVu Sans"])),
            None
        );
        assert_eq!(pick_mono_font(&[]), None);
    }

    #[test]
    fn no_candidate_installed_leaves_the_system_font() {
        assert_eq!(pick_ui_font(&installed(&["Papyrus"])), None);
        assert_eq!(pick_ui_font(&[]), None);
    }
}

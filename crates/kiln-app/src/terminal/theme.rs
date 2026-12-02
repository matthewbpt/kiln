//! Terminal colors that match the app theme (same background/foreground as code blocks).

use kiln_terminal::{Rgb, Theme};

use crate::terminal::paint::PaintStyle;
use crate::theme::Appearance;

const fn rgb(hex: u32) -> Rgb {
    Rgb::new((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

/// Default colors and the 16 ANSI colors for an appearance.
pub fn terminal_theme(appearance: Appearance) -> Theme {
    match appearance {
        Appearance::Light => Theme {
            foreground: rgb(0x18181b),
            background: rgb(0xfdfdfd),
            cursor: Some(rgb(0x3156d8)),
            palette: [
                rgb(0x27272a),
                rgb(0xb91c1c),
                rgb(0x047857),
                rgb(0xa16207),
                rgb(0x1d4ed8),
                rgb(0x7e22ce),
                rgb(0x0e7490),
                rgb(0xd4d4d8),
                rgb(0x52525b),
                rgb(0xdc2626),
                rgb(0x059669),
                rgb(0xca8a04),
                rgb(0x2563eb),
                rgb(0x9333ea),
                rgb(0x0891b2),
                rgb(0xf4f4f5),
            ],
        },
        Appearance::Dark => Theme {
            foreground: rgb(0xe5e5e5),
            background: rgb(0x0f0f0f),
            cursor: Some(rgb(0x7c93f5)),
            palette: [
                rgb(0x1c1c1c),
                rgb(0xf87171),
                rgb(0x34d399),
                rgb(0xfbbf24),
                rgb(0x60a5fa),
                rgb(0xc084fc),
                rgb(0x22d3ee),
                rgb(0xd4d4d4),
                rgb(0x525252),
                rgb(0xfca5a5),
                rgb(0x6ee7b7),
                rgb(0xfcd34d),
                rgb(0x93c5fd),
                rgb(0xd8b4fe),
                rgb(0x67e8f9),
                rgb(0xfafafa),
            ],
        },
    }
}

/// Selection colors for an appearance.
pub fn paint_style(appearance: Appearance) -> PaintStyle {
    match appearance {
        Appearance::Light => PaintStyle {
            selection_bg: rgb(0xc7d2fe),
            selection_fg: Some(rgb(0x18181b)),
        },
        Appearance::Dark => PaintStyle {
            selection_bg: rgb(0x33407a),
            selection_fg: Some(rgb(0xf5f5f5)),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn light_and_dark_differ_and_text_contrasts_with_its_background() {
        let light = terminal_theme(Appearance::Light);
        let dark = terminal_theme(Appearance::Dark);
        assert_ne!(light.background, dark.background);
        let luma = |c: Rgb| u32::from(c.r) * 3 + u32::from(c.g) * 6 + u32::from(c.b);
        assert!(luma(light.foreground) < luma(light.background));
        assert!(luma(dark.foreground) > luma(dark.background));
    }
}

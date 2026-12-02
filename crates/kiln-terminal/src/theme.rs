//! Colors supplied by the UI. Cells in a [`crate::Snapshot`] are resolved
//! against this theme, so the renderer never sees palette indices.

use ghostty_vt::style::{Palette, RgbColor};

/// An sRGB color.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rgb {
    /// Red.
    pub r: u8,
    /// Green.
    pub g: u8,
    /// Blue.
    pub b: u8,
}

impl Rgb {
    /// Build a color from components.
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }
}

impl From<RgbColor> for Rgb {
    fn from(c: RgbColor) -> Self {
        Self::new(c.r, c.g, c.b)
    }
}

impl From<Rgb> for RgbColor {
    fn from(c: Rgb) -> Self {
        RgbColor {
            r: c.r,
            g: c.g,
            b: c.b,
        }
    }
}

/// Default colors and the 16 base ANSI colors. Indices 16–255 are generated
/// from these (xterm cube + grayscale ramp) by libghostty.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    /// Default foreground.
    pub foreground: Rgb,
    /// Default background.
    pub background: Rgb,
    /// Cursor color; `None` uses the foreground.
    pub cursor: Option<Rgb>,
    /// ANSI colors 0–15.
    pub palette: [Rgb; 16],
}

impl Default for Theme {
    /// Ghostty's built-in defaults.
    fn default() -> Self {
        let p = Palette::default();
        Self {
            foreground: Rgb::new(0xff, 0xff, 0xff),
            background: Rgb::new(0x28, 0x2c, 0x34),
            cursor: None,
            palette: std::array::from_fn(|i| p.0[i].into()),
        }
    }
}

impl Theme {
    pub(crate) fn full_palette(&self) -> Palette {
        let mut base = Palette::default();
        for (i, c) in self.palette.iter().enumerate() {
            base.0[i] = (*c).into();
        }
        Palette::generate(
            Some(&base),
            None,
            self.background.into(),
            self.foreground.into(),
            true,
        )
    }
}

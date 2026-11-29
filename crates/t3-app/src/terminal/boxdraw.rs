//! Box-drawing and block-element glyphs as geometry.
//!
//! Fonts rarely join these across cells once the line height exceeds the font's em box, so the
//! renderer draws them as quads instead of shaping them. [`rects`] returns the filled rectangles
//! (in pixels, relative to the cell's top-left) for a character, or `None` when the font should
//! draw it (diagonals, braille, ordinary text).

/// One line segment's weight in a junction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Weight {
    None,
    Light,
    Heavy,
    Double,
}

/// The four arms of a box-drawing character.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arms {
    pub left: Weight,
    pub up: Weight,
    pub right: Weight,
    pub down: Weight,
}

/// A filled rectangle in pixels, relative to the cell's top-left, with an opacity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quad {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub alpha: f32,
}

/// `U+2500..=U+2570`, then `U+2574..=U+257F`; four digits per entry: left, up, right, down
/// (0 none, 1 light, 2 heavy, 3 double). Dashed variants are drawn solid.
const LINES: [&str; 113 + 12] = [
    "1010", "2020", "0101", "0202", "1010", "2020", "0101", "0202", "1010", "2020", "0101",
    "0202", // 2500-250B
    "0011", "0021", "0012", "0022", "1001", "2001", "1002", "2002", // 250C-2513
    "0110", "0120", "0210", "0220", "1100", "2100", "1200", "2200", // 2514-251B
    "0111", "0121", "0211", "0112", "0212", "0221", "0122", "0222", // 251C-2523
    "1101", "2101", "1201", "1102", "1202", "2201", "2102", "2202", // 2524-252B
    "1011", "2011", "1021", "2021", "1012", "2012", "1022", "2022", // 252C-2533
    "1110", "2110", "1120", "2120", "1210", "2210", "1220", "2220", // 2534-253B
    "1111", "2111", "1121", "2121", "1211", "1112", "1212", "2211", // 253C-2543
    "1221", "2112", "1122", "2221", "2122", "2212", "1222", "2222", // 2544-254B
    "1010", "2020", "0101", "0202", // 254C-254F
    "3030", "0303", "0031", "0013", "0033", "3001", "1003", "3003", // 2550-2557
    "0130", "0310", "0330", "3100", "1300", "3300", "0131", "0313", // 2558-255F
    "0333", "3101", "1303", "3303", "3031", "1013", "3033", "3130", // 2560-2567
    "1310", "3330", "3131", "1313", "3333", // 2568-256C
    "0011", "1001", "1100", "0110", // 256D-2570 (rounded corners drawn square)
    "1000", "0100", "0010", "0001", "2000", "0200", "0020", "0002", // 2574-257B
    "1020", "0102", "2010", "0201", // 257C-257F
];

/// The arms of a box-drawing line character, if `c` is one the table covers.
pub fn arms(c: char) -> Option<Arms> {
    let code = c as u32;
    let index = match code {
        0x2500..=0x2570 => code - 0x2500,
        0x2574..=0x257F => code - 0x2574 + 0x71,
        _ => return None,
    };
    let digits = LINES.get(index as usize)?.as_bytes();
    let w = |b: u8| match b {
        b'1' => Weight::Light,
        b'2' => Weight::Heavy,
        b'3' => Weight::Double,
        _ => Weight::None,
    };
    Some(Arms {
        left: w(digits[0]),
        up: w(digits[1]),
        right: w(digits[2]),
        down: w(digits[3]),
    })
}

/// Whether the renderer draws `c` itself (so the cell's text is left blank).
pub fn is_drawn(c: char) -> bool {
    rects(c, 8., 16., 1.).is_some()
}

/// The rectangles that draw `c` in a `w`×`h` cell with `light`-pixel-thick light lines (heavy
/// lines are 2.2× that, double lines are two light lines a light width apart).
pub fn rects(c: char, w: f32, h: f32, light: f32) -> Option<Vec<Quad>> {
    if let Some(arms) = arms(c) {
        return Some(merge(line_rects(arms, w, h, light)));
    }
    block_rects(c, w, h)
}

fn solid(x0: f32, y0: f32, x1: f32, y1: f32) -> Quad {
    Quad {
        x0,
        y0,
        x1,
        y1,
        alpha: 1.,
    }
}

fn block_rects(c: char, w: f32, h: f32) -> Option<Vec<Quad>> {
    let code = c as u32;
    let frac = |x0: f32, y0: f32, x1: f32, y1: f32| solid(x0 * w, y0 * h, x1 * w, y1 * h);
    let shade = |alpha: f32| Quad {
        x0: 0.,
        y0: 0.,
        x1: w,
        y1: h,
        alpha,
    };
    // Quadrants: upper-left, upper-right, lower-left, lower-right.
    let quads = |ul: bool, ur: bool, ll: bool, lr: bool| {
        let mut out = Vec::new();
        for (on, x, y) in [(ul, 0., 0.), (ur, 0.5, 0.), (ll, 0., 0.5), (lr, 0.5, 0.5)] {
            if on {
                out.push(frac(x, y, x + 0.5, y + 0.5));
            }
        }
        out
    };
    Some(match code {
        0x2580 => vec![frac(0., 0., 1., 0.5)],
        0x2581..=0x2588 => {
            let n = (code - 0x2580) as f32 / 8.;
            vec![frac(0., 1. - n, 1., 1.)]
        }
        0x2589..=0x258F => {
            let n = (0x2590 - code) as f32 / 8.;
            vec![frac(0., 0., n, 1.)]
        }
        0x2590 => vec![frac(0.5, 0., 1., 1.)],
        0x2591 => vec![shade(0.25)],
        0x2592 => vec![shade(0.5)],
        0x2593 => vec![shade(0.75)],
        0x2594 => vec![frac(0., 0., 1., 0.125)],
        0x2595 => vec![frac(0.875, 0., 1., 1.)],
        0x2596 => quads(false, false, true, false),
        0x2597 => quads(false, false, false, true),
        0x2598 => quads(true, false, false, false),
        0x2599 => quads(true, false, true, true),
        0x259A => quads(true, false, false, true),
        0x259B => quads(true, true, true, false),
        0x259C => quads(true, true, false, true),
        0x259D => quads(false, true, false, false),
        0x259E => quads(false, true, true, false),
        0x259F => quads(false, true, true, true),
        _ => return None,
    })
}

fn thickness(weight: Weight, light: f32) -> f32 {
    match weight {
        Weight::None => 0.,
        Weight::Light | Weight::Double => light,
        Weight::Heavy => (light * 2.2).max(light + 1.),
    }
}

/// Offsets from the center line of the strips a weight draws (one for light/heavy, two for double).
fn strips(weight: Weight, light: f32) -> Vec<f32> {
    match weight {
        Weight::None => vec![],
        Weight::Light | Weight::Heavy => vec![0.],
        Weight::Double => vec![-light, light],
    }
}

/// Half the extent of an arm's drawing across its own axis.
fn half_extent(weight: Weight, light: f32) -> f32 {
    match weight {
        Weight::Double => light + light / 2.,
        other => thickness(other, light) / 2.,
    }
}

fn line_rects(a: Arms, w: f32, h: f32, light: f32) -> Vec<Quad> {
    let (cx, cy) = (w / 2., h / 2.);
    let mut out = Vec::new();
    // Horizontal arms: `dir` is -1 (left) or +1 (right) from the center.
    for (weight, dir) in [(a.left, -1.), (a.right, 1.)] {
        for offset in strips(weight, light) {
            let t = thickness(weight, light);
            let y = cy + offset;
            let start = arm_start(
                offset,
                if offset == 0. {
                    // The thickest perpendicular arm decides how far the arm reaches across.
                    half_extent(a.up, light).max(half_extent(a.down, light))
                } else {
                    0.
                },
                if offset < 0. { a.up } else { a.down },
                a.up == Weight::None && a.down == Weight::None,
                light,
            );
            let (x_edge, x_start) = (if dir < 0. { 0. } else { w }, cx + dir * start);
            out.push(solid(
                x_edge.min(x_start),
                y - t / 2.,
                x_edge.max(x_start),
                y + t / 2.,
            ));
        }
    }
    for (weight, dir) in [(a.up, -1.), (a.down, 1.)] {
        for offset in strips(weight, light) {
            let t = thickness(weight, light);
            let x = cx + offset;
            let start = arm_start(
                offset,
                if offset == 0. {
                    half_extent(a.left, light).max(half_extent(a.right, light))
                } else {
                    0.
                },
                if offset < 0. { a.left } else { a.right },
                a.left == Weight::None && a.right == Weight::None,
                light,
            );
            let (y_edge, y_start) = (if dir < 0. { 0. } else { h }, cy + dir * start);
            out.push(solid(
                x - t / 2.,
                y_edge.min(y_start),
                x + t / 2.,
                y_edge.max(y_start),
            ));
        }
    }
    out
}

/// Joins quads that continue each other (the two halves of a straight line).
fn merge(mut quads: Vec<Quad>) -> Vec<Quad> {
    let mut i = 0;
    while i < quads.len() {
        let mut merged = false;
        for j in i + 1..quads.len() {
            let (a, b) = (quads[i], quads[j]);
            let horizontal = a.y0 == b.y0 && a.y1 == b.y1 && a.x0 <= b.x1 && b.x0 <= a.x1;
            let vertical = a.x0 == b.x0 && a.x1 == b.x1 && a.y0 <= b.y1 && b.y0 <= a.y1;
            if horizontal || vertical {
                quads[i] = Quad {
                    x0: a.x0.min(b.x0),
                    y0: a.y0.min(b.y0),
                    x1: a.x1.max(b.x1),
                    y1: a.y1.max(b.y1),
                    alpha: 1.,
                };
                quads.remove(j);
                merged = true;
                break;
            }
        }
        if !merged {
            i += 1;
        }
    }
    quads
}

/// How far from the center an arm's strip starts, along its own axis (negative: it reaches past
/// the center to cover the corner).
///
/// - a single (light/heavy) strip reaches `cross` past the center so corners fill in;
/// - a double strip with a perpendicular arm on its side stops at that arm's inner edge;
/// - a double strip with nothing on its side runs through the corner.
fn arm_start(offset: f32, cross: f32, side_arm: Weight, no_perpendicular: bool, light: f32) -> f32 {
    if offset == 0. {
        return -cross;
    }
    if side_arm != Weight::None {
        let inner = match side_arm {
            Weight::Double => light - light / 2.,
            other => -thickness(other, light) / 2.,
        };
        return inner;
    }
    if no_perpendicular {
        return 0.;
    }
    -(light + light / 2.)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn union_width(quads: &[Quad]) -> (f32, f32, f32, f32) {
        let x0 = quads.iter().map(|q| q.x0).fold(f32::MAX, f32::min);
        let y0 = quads.iter().map(|q| q.y0).fold(f32::MAX, f32::min);
        let x1 = quads.iter().map(|q| q.x1).fold(f32::MIN, f32::max);
        let y1 = quads.iter().map(|q| q.y1).fold(f32::MIN, f32::max);
        (x0, y0, x1, y1)
    }

    #[test]
    fn classifies_box_drawing_and_blocks_but_not_text() {
        for c in ['─', '│', '┌', '╬', '╭', '█', '▄', '▀', '░', '▚'] {
            assert!(is_drawn(c), "{c} should be drawn as quads");
        }
        for c in ['a', ' ', '╱', '→', '⣿', '\u{e0b0}'] {
            assert!(!is_drawn(c), "{c} is left to the font");
        }
    }

    #[test]
    fn corner_arms_match_the_character() {
        let a = arms('┌').unwrap();
        assert_eq!(
            (a.left, a.up, a.right, a.down),
            (Weight::None, Weight::None, Weight::Light, Weight::Light)
        );
        let a = arms('┫').unwrap();
        assert_eq!(
            (a.left, a.up, a.right, a.down),
            (Weight::Heavy, Weight::Heavy, Weight::None, Weight::Heavy)
        );
        let a = arms('╩').unwrap();
        assert_eq!(
            (a.left, a.up, a.right, a.down),
            (Weight::Double, Weight::Double, Weight::Double, Weight::None)
        );
        let a = arms('╿').unwrap();
        assert_eq!((a.up, a.down), (Weight::Heavy, Weight::Light));
    }

    #[test]
    fn horizontal_line_spans_the_cell_edge_to_edge_so_neighbours_join() {
        let quads = rects('─', 8., 16., 1.).unwrap();
        assert_eq!(quads.len(), 1);
        let q = quads[0];
        assert_eq!((q.x0, q.x1), (0., 8.));
        assert_eq!((q.y0, q.y1), (7.5, 8.5));
    }

    #[test]
    fn vertical_line_spans_the_full_line_height() {
        let q = rects('│', 8., 16., 1.).unwrap()[0];
        assert_eq!((q.y0, q.y1), (0., 16.));
        assert_eq!((q.x0, q.x1), (3.5, 4.5));
    }

    #[test]
    fn corner_fills_the_join_square() {
        // ┌ : the right arm starts at the vertical arm's left edge, the down arm at the
        // horizontal arm's top edge, so no notch is left at the corner.
        let quads = rects('┌', 8., 16., 1.).unwrap();
        let (x0, y0, x1, y1) = union_width(&quads);
        assert_eq!((x0, y0, x1, y1), (3.5, 7.5, 8., 16.));
    }

    #[test]
    fn heavy_is_thicker_than_light() {
        let light = rects('─', 8., 16., 1.).unwrap()[0];
        let heavy = rects('━', 8., 16., 1.).unwrap()[0];
        assert!(heavy.y1 - heavy.y0 > light.y1 - light.y0);
    }

    #[test]
    fn double_lines_are_two_strips() {
        let quads = rects('═', 8., 16., 1.).unwrap();
        assert_eq!(quads.len(), 2);
        assert!(quads[0].y1 < quads[1].y0, "strips don't touch");
    }

    #[test]
    fn double_corner_inner_strips_stop_at_the_inner_corner() {
        // ╔ : outer strips meet in the corner, inner strips are shorter.
        let quads = rects('╔', 8., 16., 1.).unwrap();
        assert_eq!(quads.len(), 4);
        let widest = quads.iter().map(|q| q.x1 - q.x0).fold(0., f32::max);
        let narrowest = quads
            .iter()
            .filter(|q| q.y1 - q.y0 < 2.)
            .map(|q| q.x1 - q.x0)
            .fold(f32::MAX, f32::min);
        assert!(narrowest < widest);
    }

    #[test]
    fn block_elements_cover_the_expected_fractions() {
        let full = rects('█', 8., 16., 1.).unwrap();
        assert_eq!(
            (full[0].x0, full[0].y0, full[0].x1, full[0].y1),
            (0., 0., 8., 16.)
        );
        let lower = rects('▄', 8., 16., 1.).unwrap()[0];
        assert_eq!((lower.y0, lower.y1), (8., 16.));
        let left = rects('▌', 8., 16., 1.).unwrap()[0];
        assert_eq!((left.x0, left.x1), (0., 4.));
        let shade = rects('▒', 8., 16., 1.).unwrap()[0];
        assert_eq!(shade.alpha, 0.5);
        let quad = rects('▚', 8., 16., 1.).unwrap();
        assert_eq!(quad.len(), 2);
    }

    #[test]
    fn table_covers_every_character_in_range() {
        for code in (0x2500..=0x2570).chain(0x2574..=0x257F) {
            assert!(arms(char::from_u32(code).unwrap()).is_some(), "{code:x}");
        }
        assert!(arms('\u{2571}').is_none());
    }
}

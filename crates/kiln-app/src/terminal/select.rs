//! Word / line selection ranges for double and triple clicks.

use kiln_terminal::{CellWidth, Row};

fn is_word(c: &str) -> bool {
    c.chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || "_-./~:@%+=#".contains(c))
}

/// Inclusive column range of the word under `col` (the run of word characters, or the run of
/// blanks / punctuation when the click landed on one). Wide-glyph tails map to their head.
pub fn word_range(row: &Row, col: u16) -> (u16, u16) {
    let cells = &row.cells;
    if cells.is_empty() {
        return (0, 0);
    }
    let last = cells.len() - 1;
    let mut at = (col as usize).min(last);
    while at > 0 && cells[at].width == CellWidth::SpacerTail {
        at -= 1;
    }
    let class = |ix: usize| -> u8 {
        let t = cells[ix].text.as_str();
        if t.is_empty() {
            0
        } else if is_word(t) {
            1
        } else {
            2
        }
    };
    let target = class(at);
    let mut start = at;
    while start > 0 && class(start - 1) == target {
        start -= 1;
    }
    let mut end = at;
    while end < last && class(end + 1) == target {
        end += 1;
    }
    (start as u16, end as u16)
}

#[cfg(test)]
mod tests {
    use kiln_terminal::Cell;

    use super::*;

    fn row(text: &str) -> Row {
        Row {
            generation: 0,
            cells: text
                .chars()
                .map(|c| Cell {
                    text: if c == ' ' {
                        String::new()
                    } else {
                        c.to_string()
                    },
                    ..Cell::default()
                })
                .collect(),
        }
    }

    #[test]
    fn selects_the_word_under_the_click() {
        let r = row("git commit -m  foo/bar.rs");
        assert_eq!(word_range(&r, 5), (4, 9));
        assert_eq!(word_range(&r, 0), (0, 2));
        assert_eq!(word_range(&r, 20), (15, 24), "paths stay in one word");
    }

    #[test]
    fn clicking_blank_space_selects_the_blank_run() {
        let r = row("ab   cd");
        assert_eq!(word_range(&r, 3), (2, 4));
    }
}

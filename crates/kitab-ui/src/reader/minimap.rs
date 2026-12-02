// SPDX-License-Identifier: AGPL-3.0-or-later

//! The editor's minimap (text and data files): the whole file drawn small
//! beside it, a band of a few pixels per row, each word a short bar in its
//! colour. A long file is sampled (one row per band), so a 100,000-line log
//! draws no more bars than fit, and the bars are worked out once per edit,
//! fold or size. Plain data here, tested on its own; `editor.rs` draws it.

use kitab_md::TokenKind;
use kitab_md::code::Lang;

/// The minimap's width, in pixels.
pub const WIDTH: f32 = 88.0;
/// One row's band, in pixels.
pub const ROW: f32 = 3.0;
/// One character's width in the bars.
pub const CHAR: f32 = 1.0;
/// Characters of a line drawn (the rest is past the minimap's edge).
const MAX_CHARS: usize = 80;

/// A bar: where it starts along its row (characters), how many characters,
/// and its colour's kind (`None`: plain text).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bar {
    pub band: usize,
    pub col: usize,
    pub len: usize,
    pub kind: Option<TokenKind>,
}

/// The editor row each band shows: every row while they fit, else rows
/// spread evenly over the bands.
pub fn sample(rows: usize, bands: usize) -> Vec<usize> {
    if rows == 0 || bands == 0 {
        return Vec::new();
    }
    if rows <= bands {
        return (0..rows).collect();
    }
    (0..bands).map(|b| b * rows / bands).collect()
}

/// A line's bars: each run of non-blank characters, split where its colour
/// changes. Tabs count as one column, as the editor shows them.
pub fn bars(lang: Lang, line: &str, band: usize) -> Vec<Bar> {
    let tokens = lang.tokens(line);
    let kind_at = |byte: usize| {
        tokens
            .iter()
            .find(|t| t.start <= byte && byte < t.end)
            .map(|t| t.kind)
    };
    let mut out: Vec<Bar> = Vec::new();
    for (col, (byte, c)) in line.char_indices().take(MAX_CHARS).enumerate() {
        if c.is_whitespace() {
            continue;
        }
        let kind = kind_at(byte);
        match out.last_mut() {
            Some(b) if b.col + b.len == col && b.kind == kind => b.len += 1,
            _ => out.push(Bar {
                band,
                col,
                len: 1,
                kind,
            }),
        }
    }
    out
}

/// Where the view's box sits on the minimap: (top, height) in pixels, for
/// `rows` rows of which `first` is at the top and `shown` fit, over `bands`
/// bands.
pub fn view_box(rows: usize, bands: usize, first: f32, shown: f32) -> (f32, f32) {
    if rows == 0 {
        return (0.0, 0.0);
    }
    let per_row = if rows <= bands {
        ROW
    } else {
        bands as f32 * ROW / rows as f32
    };
    (first.max(0.0) * per_row, (shown * per_row).max(ROW * 2.0))
}

/// The row under a point `y` pixels down the minimap.
pub fn row_at(rows: usize, bands: usize, y: f32) -> usize {
    if rows == 0 {
        return 0;
    }
    let row = if rows <= bands {
        y / ROW
    } else {
        y / (bands as f32 * ROW) * rows as f32
    };
    (row.max(0.0) as usize).min(rows - 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_files_show_every_row_long_ones_a_sample() {
        assert_eq!(sample(3, 100), [0, 1, 2]);
        assert!(sample(0, 100).is_empty());
        let s = sample(100_000, 200);
        assert_eq!(s.len(), 200);
        assert_eq!(s[0], 0);
        assert_eq!(s[199], 99_500);
        assert!(s.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn bars_follow_words_and_colours() {
        let b = bars(Lang::Json, r#"  "a": 1,"#, 4);
        // `"a"` (a key), `:`, then `1` and `,` (number, punctuation).
        let runs: Vec<(usize, usize, Option<TokenKind>)> =
            b.iter().map(|b| (b.col, b.len, b.kind)).collect();
        assert_eq!(
            runs,
            [
                (2, 3, Some(TokenKind::Function)),
                (5, 1, Some(TokenKind::Punctuation)),
                (7, 1, Some(TokenKind::Number)),
                (8, 1, Some(TokenKind::Punctuation)),
            ]
        );
        assert!(b.iter().all(|b| b.band == 4));
        // Plain text: one bar per word; nothing past the edge.
        let b = bars(Lang::Plain, "two words", 0);
        assert_eq!(b.len(), 2);
        assert!(bars(Lang::Plain, &"x".repeat(500), 0)[0].len <= 80);
        assert!(bars(Lang::Plain, "", 0).is_empty());
    }

    #[test]
    fn the_view_box_and_clicks_agree() {
        // Short: rows are bands.
        assert_eq!(view_box(50, 200, 10.0, 20.0), (30.0, 60.0));
        assert_eq!(row_at(50, 200, 31.0), 10);
        // Long: the box shrinks with the file, and a click maps back.
        let (top, h) = view_box(10_000, 200, 5_000.0, 40.0);
        assert!((top - 300.0).abs() < 1e-3, "{top}");
        assert!(h >= ROW * 2.0);
        assert_eq!(row_at(10_000, 200, 300.0), 5_000);
        assert_eq!(row_at(10_000, 200, 10_000.0), 9_999, "past the end");
        assert_eq!(row_at(0, 200, 5.0), 0);
    }
}

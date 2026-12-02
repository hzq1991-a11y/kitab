// SPDX-License-Identifier: AGPL-3.0-or-later

//! Folded lines in the text editor (JSON's objects and arrays): which lines
//! show, and the editor's rows mapped to lines and back. Plain data, tested
//! on its own; the editor keeps the result until the text or the folds change.

use kitab_md::code::Fold;
use std::collections::BTreeSet;

/// The lines that show, in order, when the ranges starting at `folded` are
/// closed: a closed fold hides its lines after the first, up to and
/// including its last (the closing bracket shows on the first line's end).
pub fn visible_lines(line_count: usize, folds: &[Fold], folded: &BTreeSet<usize>) -> Vec<usize> {
    let mut out = Vec::with_capacity(line_count);
    let mut line = 0;
    // `folds` is sorted by start; only closed ones matter.
    let mut closed = folds
        .iter()
        .filter(|f| folded.contains(&f.start))
        .peekable();
    while line < line_count {
        out.push(line);
        // Skip folds that start before this line (inside a skipped range).
        while closed.peek().is_some_and(|f| f.start < line) {
            closed.next();
        }
        match closed.peek() {
            Some(f) if f.start == line => {
                line = f.end + 1;
                closed.next();
            }
            _ => line += 1,
        }
    }
    out
}

/// The row showing `line`; a hidden line gives the row of the fold that
/// hides it.
pub fn row_of(rows: &[usize], line: usize) -> usize {
    match rows.binary_search(&line) {
        Ok(r) => r,
        Err(r) => r.saturating_sub(1),
    }
}

/// The fold (if closed) that hides `line`: one starting before it and
/// ending at or after it.
pub fn hiding(folds: &[Fold], folded: &BTreeSet<usize>, line: usize) -> Option<Fold> {
    folds
        .iter()
        .filter(|f| folded.contains(&f.start) && f.start < line && line <= f.end)
        // The outermost: opening it shows the line, or the next fold in.
        .min_by_key(|f| f.start)
        .copied()
}

/// The fold starting on `line`, if any.
pub fn starting_at(folds: &[Fold], line: usize) -> Option<Fold> {
    folds
        .binary_search_by_key(&line, |f| f.start)
        .ok()
        .map(|i| folds[i])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(start: usize, end: usize) -> Fold {
        Fold { start, end }
    }

    // {            0
    //   "a": [     1
    //     1        2
    //   ],         3
    //   "b": {     4
    //     "c": [   5
    //       1      6
    //     ]        7
    //   }          8
    // }            9
    const FOLDS: [Fold; 4] = [
        Fold { start: 0, end: 9 },
        Fold { start: 1, end: 3 },
        Fold { start: 4, end: 8 },
        Fold { start: 5, end: 7 },
    ];

    fn closed(lines: &[usize]) -> BTreeSet<usize> {
        lines.iter().copied().collect()
    }

    #[test]
    fn nothing_folded_shows_every_line() {
        assert_eq!(
            visible_lines(10, &FOLDS, &closed(&[])),
            (0..10).collect::<Vec<_>>()
        );
        assert_eq!(visible_lines(0, &FOLDS, &closed(&[])), Vec::<usize>::new());
    }

    #[test]
    fn folds_hide_their_inside_and_closing_line() {
        assert_eq!(
            visible_lines(10, &FOLDS, &closed(&[1])),
            [0, 1, 4, 5, 6, 7, 8, 9]
        );
        assert_eq!(
            visible_lines(10, &FOLDS, &closed(&[1, 5])),
            [0, 1, 4, 5, 8, 9]
        );
        // A fold inside a closed one changes nothing further.
        assert_eq!(
            visible_lines(10, &FOLDS, &closed(&[4, 5])),
            [0, 1, 2, 3, 4, 9]
        );
        assert_eq!(visible_lines(10, &FOLDS, &closed(&[0, 5])), [0]);
        // A fold past the end (the text shrank) is ignored.
        assert_eq!(visible_lines(3, &[f(1, 8)], &closed(&[1])), [0, 1]);
    }

    #[test]
    fn rows_and_lines_map_both_ways() {
        let rows = visible_lines(10, &FOLDS, &closed(&[1, 5]));
        assert_eq!(row_of(&rows, 0), 0);
        assert_eq!(row_of(&rows, 4), 2);
        assert_eq!(row_of(&rows, 9), 5);
        // Hidden lines map to the row of their fold's first line.
        assert_eq!(row_of(&rows, 2), 1);
        assert_eq!(row_of(&rows, 6), 3);
        assert_eq!(rows[row_of(&rows, 8)], 8);
    }

    #[test]
    fn the_outermost_closed_fold_hides_a_line() {
        let c = closed(&[4, 5]);
        assert_eq!(hiding(&FOLDS, &c, 6), Some(f(4, 8)));
        assert_eq!(hiding(&FOLDS, &c, 8), Some(f(4, 8)));
        assert_eq!(hiding(&FOLDS, &c, 4), None, "its first line shows");
        assert_eq!(hiding(&FOLDS, &c, 9), None);
        assert_eq!(starting_at(&FOLDS, 5), Some(f(5, 7)));
        assert_eq!(starting_at(&FOLDS, 6), None);
    }

    #[test]
    fn a_large_file_folds_quickly() {
        // 200,000 lines, every tenth opening a 5-line object, all closed.
        let folds: Vec<Fold> = (0..20_000).map(|i| f(i * 10, i * 10 + 5)).collect();
        let all: BTreeSet<usize> = folds.iter().map(|f| f.start).collect();
        let started = std::time::Instant::now();
        let rows = visible_lines(200_000, &folds, &all);
        assert_eq!(rows.len(), 200_000 - 20_000 * 5);
        assert!(
            started.elapsed().as_millis() < 500,
            "{:?}",
            started.elapsed()
        );
    }
}

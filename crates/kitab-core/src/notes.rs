// SPDX-License-Identifier: AGPL-3.0-or-later

//! Footnotes as popovers (PLAN.md Phase 4, MANIFEST `epub/03`): whether a link
//! is a note mark, and the note's text cut from the page it points at.

use crate::{RectPt, TextChar};

/// The characters whose centres fall inside `rect`: a link's own text.
pub fn text_in(chars: &[TextChar], rect: RectPt) -> String {
    chars
        .iter()
        .filter(|c| {
            let (cx, cy) = (c.rect.x + c.rect.w / 2.0, c.rect.y + c.rect.h / 2.0);
            cx >= rect.x && cx <= rect.x + rect.w && cy >= rect.y && cy <= rect.y + rect.h
        })
        .map(|c| c.ch)
        .collect()
}

/// A link whose own text is a note mark: a number, a letter, `*`, `†`, `‡`,
/// `§`, a short roman numeral, optionally in brackets.
pub fn is_note_mark(text: &str) -> bool {
    let t = text
        .trim()
        .trim_matches(|c: char| matches!(c, '[' | ']' | '(' | ')' | '{' | '}'))
        .trim();
    if t.is_empty() || t.chars().count() > 4 {
        return false;
    }
    let all = |f: fn(char) -> bool| t.chars().all(f);
    all(|c| c.is_ascii_digit())
        || all(|c| matches!(c, '*' | '†' | '‡' | '§' | '¶'))
        || all(|c| "ivxlcIVXLC".contains(c))
        || (t.chars().count() == 1 && t.chars().all(char::is_alphabetic))
        // Superscript digits, as some books write them.
        || all(|c| "⁰¹²³⁴⁵⁶⁷⁸⁹".contains(c))
}

/// The text of a note near `y`, keeping the engine's logical reading order.
/// With `mark`, require a matching entry rather than unrelated destination text.
pub fn note_text(chars: &[TextChar], y: Option<f32>, mark: Option<&str>, max: usize) -> String {
    let mut lines: Vec<NoteLine> = Vec::new();
    let mut current = None;
    for ch in chars {
        if current != Some(ch.line) {
            current = Some(ch.line);
            lines.push(NoteLine {
                left: ch.rect.x,
                right: ch.rect.x,
                top: ch.rect.y,
                bottom: ch.rect.y,
                text: String::new(),
            });
        }
        let line = lines.last_mut().unwrap();
        line.left = line.left.min(ch.rect.x);
        line.right = line.right.max(ch.rect.x + ch.rect.w);
        line.top = line.top.min(ch.rect.y);
        line.bottom = line.bottom.max(ch.rect.y + ch.rect.h);
        line.text.push(ch.ch);
    }
    note_excerpt(&lines, y, mark, max, false)
}

/// PDF glyph boxes can merge columns or separate low punctuation. Recover the
/// visual lines for this excerpt without changing selection or other formats.
pub fn pdf_note_text(chars: &[TextChar], y: Option<f32>, mark: Option<&str>, max: usize) -> String {
    note_excerpt(&note_lines(chars), y, mark, max, true)
}

fn note_excerpt(
    lines: &[NoteLine],
    y: Option<f32>,
    mark: Option<&str>,
    max: usize,
    columns: bool,
) -> String {
    if max == 0 || y.is_some_and(|y| !y.is_finite()) {
        return String::new();
    }
    let start = if let Some(mark) = mark {
        let mark = normalized_mark(mark);
        lines
            .iter()
            .enumerate()
            .filter(|(_, line)| {
                mark_prefix(&line.text).is_some_and(|(head, rest)| {
                    normalized_mark(head) == mark
                        && !rest.trim().is_empty()
                        && (!columns || pdf_note_candidate(&line.text, head, rest))
                })
            })
            .filter_map(|(index, line)| {
                let distance = y.map_or(0.0, |y| (line.top - y).max(y - line.bottom).max(0.0));
                // A destination can precede its note by a few lines. Search by
                // physical distance, not a line count that changes with columns.
                (distance <= (line.height() * 6.0).max(36.0)).then_some((index, distance))
            })
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(index, _)| index)
    } else {
        lines
            .iter()
            .position(|line| line.bottom > y.unwrap_or(f32::MIN) + 1.0)
    };
    let Some(start) = start else {
        return String::new();
    };
    let anchor = &lines[start];
    let (mut column_left, mut column_right) = (f32::NEG_INFINITY, f32::INFINITY);
    if columns {
        for line in lines {
            let overlap = anchor.bottom.min(line.bottom) - anchor.top.max(line.top);
            if overlap < anchor.height().min(line.height()) * 0.5 {
                continue;
            }
            if line.right < anchor.left {
                column_left = column_left.max((line.right + anchor.left) * 0.5);
            } else if line.left > anchor.right {
                column_right = column_right.min((anchor.right + line.left) * 0.5);
            }
        }
    }
    let mut out = String::new();
    let mut last_bottom: Option<f32> = None;
    for line in &lines[start..] {
        // Use the gutter, not the first line's ink width: a short opening
        // can have continuation lines indented beyond its last glyph.
        if line.left >= column_right || line.left < column_left {
            continue;
        }
        let text = line.text.trim();
        if text.is_empty() {
            continue;
        }
        if let Some(prev) = last_bottom {
            if line.top - prev > line.height() * 0.9 || same_marker_style(&anchor.text, text) {
                break;
            }
            if out.ends_with('-') {
                out.pop();
            } else {
                out.push(' ');
            }
        }
        out.push_str(text);
        last_bottom = Some(line.bottom);
        if out.chars().count() >= max {
            let cut: String = out.chars().take(max).collect();
            return format!("{}…", cut.trim_end());
        }
    }
    out
}

// Opaque destination names carry no semantic clue. Prefer following the link
// over presenting prose beside a parenthesized equation number as a footnote.
fn pdf_note_candidate(text: &str, head: &str, rest: &str) -> bool {
    if text.trim_start().starts_with('(')
        && normalized_mark(head).chars().all(|ch| ch.is_ascii_digit())
    {
        return false;
    }
    let roman = !head.is_empty() && head.chars().all(|ch| "IVXLC".contains(ch));
    let mut letters = rest.chars().filter(|ch| ch.is_alphabetic()).peekable();
    let uppercase_heading = letters.peek().is_some() && letters.all(char::is_uppercase);
    !(roman && uppercase_heading)
}

struct NoteLine {
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
    text: String,
}

impl NoteLine {
    fn height(&self) -> f32 {
        (self.bottom - self.top).max(1.0)
    }
}

fn note_lines(chars: &[TextChar]) -> Vec<NoteLine> {
    struct Row<'a> {
        top: f32,
        bottom: f32,
        chars: Vec<&'a TextChar>,
    }
    let mut ordered: Vec<_> = chars
        .iter()
        .filter(|c| {
            [c.rect.x, c.rect.y, c.rect.w, c.rect.h]
                .iter()
                .all(|v| v.is_finite())
        })
        .collect();
    ordered.sort_by(|a, b| a.rect.y.total_cmp(&b.rect.y));
    let mut rows: Vec<Row<'_>> = Vec::new();
    for ch in ordered {
        let top = ch.rect.y;
        let bottom = top + ch.rect.h.max(0.0);
        let row = rows.iter_mut().rev().find(|row| {
            let overlap = row.bottom.min(bottom) - row.top.max(top);
            let shorter = (row.bottom - row.top).min(bottom - top);
            if shorter <= 0.0 {
                top >= row.top && top <= row.bottom
            } else {
                overlap >= shorter * 0.5
            }
        });
        if let Some(row) = row {
            row.top = row.top.min(top);
            row.bottom = row.bottom.max(bottom);
            row.chars.push(ch);
        } else {
            rows.push(Row {
                top,
                bottom,
                chars: vec![ch],
            });
        }
    }
    let mut lines = Vec::new();
    for mut row in rows {
        row.chars.sort_by(|a, b| a.rect.x.total_cmp(&b.rect.x));
        let height = (row.bottom - row.top).max(1.0);
        let mut line: Option<NoteLine> = None;
        for ch in row.chars {
            let gap = line.as_ref().map_or(0.0, |line| ch.rect.x - line.right);
            if gap > (height * 1.5).max(12.0) {
                lines.extend(line.take());
            }
            let line = line.get_or_insert_with(|| NoteLine {
                left: ch.rect.x,
                right: ch.rect.x,
                top: row.top,
                bottom: row.bottom,
                text: String::new(),
            });
            // TeX often writes word spaces as positioning rather than a space
            // glyph. Keep punctuation in place and recover those visible gaps.
            if gap > height * 0.2
                && !line.text.is_empty()
                && !line.text.ends_with(char::is_whitespace)
                && !ch.ch.is_whitespace()
            {
                line.text.push(' ');
            }
            line.text.push(ch.ch);
            line.right = line.right.max(ch.rect.x + ch.rect.w.max(0.0));
        }
        lines.extend(line);
    }
    lines.sort_by(|a, b| a.top.total_cmp(&b.top).then(a.left.total_cmp(&b.left)));
    lines
}

fn normalized_mark(mark: &str) -> String {
    mark.trim()
        .trim_matches(|c: char| matches!(c, '[' | ']' | '(' | ')' | '{' | '}') || c.is_whitespace())
        .chars()
        .map(|c| match c {
            '⁰' => '0',
            '¹' => '1',
            '²' => '2',
            '³' => '3',
            '⁴' => '4',
            '⁵' => '5',
            '⁶' => '6',
            '⁷' => '7',
            '⁸' => '8',
            '⁹' => '9',
            _ => c,
        })
        .collect()
}

fn same_marker_style(first: &str, next: &str) -> bool {
    let Some((next_mark, _)) = mark_prefix(next) else {
        return false;
    };
    let Some((first_mark, _)) = mark_prefix(first) else {
        return true;
    };
    // A four-digit date in the prose is not the next small footnote number.
    let first_number = normalized_mark(first_mark).parse::<u32>().ok();
    let next_number = normalized_mark(next_mark).parse::<u32>().ok();
    if first_number.is_some_and(|number| number < 1000)
        && next_number.is_some_and(|number| (1500..=2999).contains(&number))
    {
        return false;
    }
    if let Some(open @ ('[' | '(' | '{')) = first.trim_start().chars().next() {
        return next.trim_start().starts_with(open);
    }
    let numeric = |mark: &str| normalized_mark(mark).chars().all(|c| c.is_ascii_digit());
    let symbolic = |mark: &str| {
        mark.chars()
            .all(|c| matches!(c, '*' | '†' | '‡' | '§' | '¶'))
    };
    numeric(first_mark) == numeric(next_mark) && symbolic(first_mark) == symbolic(next_mark)
}

/// The complete leading marker and the remaining text. In particular `[1]`
/// must not match `[11]`, and a year or a word beginning with a numeral is not
/// a note boundary. Bracketed labels need no following whitespace in a PDF.
fn mark_prefix(text: &str) -> Option<(&str, &str)> {
    let text = text.trim_start();
    let first = text.chars().next()?;
    if let Some(close) = match first {
        '[' => Some(']'),
        '(' => Some(')'),
        '{' => Some('}'),
        _ => None,
    } {
        let end = text.find(close)?;
        let mark = &text[1..end];
        return is_note_mark(mark).then_some((mark, &text[end + 1..]));
    }
    let end = text.find(|c: char| c.is_whitespace() || matches!(c, '.' | ')' | ':'))?;
    let mark = &text[..end];
    is_note_mark(mark).then_some((mark, text[end..].trim_start_matches(['.', ')', ':'])))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Lines of text 14 pt apart, `gap` extra points before line `gap_at`.
    fn page(lines: &[&str], gap_at: usize, gap: f32) -> Vec<TextChar> {
        let mut out = Vec::new();
        let mut y = 100.0;
        for (n, l) in lines.iter().enumerate() {
            if n == gap_at {
                y += gap;
            }
            for (i, ch) in l.chars().enumerate() {
                out.push(TextChar {
                    ch,
                    rect: RectPt {
                        x: 50.0 + i as f32 * 6.0,
                        y,
                        w: 6.0,
                        h: 12.0,
                    },
                    line: n as u32,
                    vertical: false,
                });
            }
            y += 14.0;
        }
        out
    }

    #[test]
    fn note_marks() {
        for yes in ["1", "12", "[3]", "(4)", "*", "†", "iv", "a", "²"] {
            assert!(is_note_mark(yes), "{yes}");
        }
        for no in ["", "Chapter 2", "see here", "12345", "page"] {
            assert!(!is_note_mark(no), "{no}");
        }
    }

    #[test]
    fn a_note_runs_to_the_next_mark_or_a_gap() {
        let chars = page(
            &[
                "Body text above the notes.",
                "1. The first footnote, shown",
                "as a popover.",
                "2. The second footnote.",
            ],
            9,
            0.0,
        );
        // y at the first note's line (100 + 14).
        assert_eq!(
            note_text(&chars, Some(114.0), None, 500),
            "1. The first footnote, shown as a popover."
        );
        assert_eq!(
            note_text(&chars, Some(142.0), None, 500),
            "2. The second footnote."
        );

        let gapped = page(&["Note one, line one", "line two", "Next section"], 2, 20.0);
        assert_eq!(
            note_text(&gapped, None, None, 500),
            "Note one, line one line two"
        );
    }

    fn positioned(out: &mut Vec<TextChar>, text: &str, x: f32, y: f32, line: u32) {
        for (i, ch) in text.chars().enumerate() {
            out.push(TextChar {
                ch,
                rect: RectPt {
                    x: x + i as f32 * 5.0,
                    y,
                    w: 5.0,
                    h: 9.0,
                },
                line,
                vertical: false,
            });
        }
    }

    #[test]
    fn citations_in_both_columns_keep_their_own_entry() {
        let mut chars = Vec::new();
        for (line, (left, right)) in [
            ("[1] First reference", "[11] Eleventh reference"),
            ("left continuation.", "right continuation."),
            ("[2] Second reference", "[12] Twelfth reference"),
        ]
        .into_iter()
        .enumerate()
        {
            let y = 100.0 + line as f32 * 11.0;
            positioned(&mut chars, left, 50.0, y, line as u32);
            positioned(&mut chars, right, 320.0, y, line as u32);
        }
        assert_eq!(
            pdf_note_text(&chars, Some(96.0), Some("1"), 700),
            "[1] First reference left continuation."
        );
        assert_eq!(
            pdf_note_text(&chars, Some(96.0), Some("11"), 700),
            "[11] Eleventh reference right continuation."
        );
        assert_eq!(
            pdf_note_text(&chars, Some(118.0), Some("12"), 700),
            "[12] Twelfth reference"
        );
    }

    #[test]
    fn low_punctuation_joins_its_glyph_row_and_positioned_spaces_return() {
        let mut chars = Vec::new();
        positioned(&mut chars, "[1] J", 50.0, 100.0, 0);
        positioned(&mut chars, ".", 75.5, 106.0, 1);
        chars.last_mut().unwrap().rect.w = 1.0;
        chars.last_mut().unwrap().rect.h = 2.0;
        positioned(&mut chars, "Deutsch", 80.0, 100.0, 0);
        positioned(&mut chars, "Quantum", 119.0, 100.0, 0);
        positioned(&mut chars, "mechanics.", 50.0, 111.0, 2);
        positioned(&mut chars, "[2] Next reference", 50.0, 122.0, 3);
        chars.reverse();
        assert_eq!(
            pdf_note_text(&chars, Some(96.0), Some("1"), 700),
            "[1] J. Deutsch Quantum mechanics."
        );
    }

    #[test]
    fn unmatched_number_does_not_show_another_reference_or_body_text() {
        let chars = page(
            &["[11] Wrong reference", "Some unrelated body text"],
            9,
            0.0,
        );
        assert_eq!(pdf_note_text(&chars, Some(96.0), Some("1"), 700), "");
        assert_eq!(note_text(&chars, Some(0.0), Some("11"), 700), "");
        let body = page(&["The formula is here.", "(10)"], 9, 0.0);
        assert_eq!(note_text(&body, Some(110.0), Some("10"), 700), "");
    }

    #[test]
    fn markers_without_spaces_and_superscripts_match_exactly() {
        let chars = page(&["[1]First entry", "[11]Eleventh entry"], 9, 0.0);
        assert_eq!(
            note_text(&chars, Some(96.0), Some("[1]"), 700),
            "[1]First entry"
        );
        assert_eq!(
            note_text(&chars, Some(110.0), Some("¹¹"), 700),
            "[11]Eleventh entry"
        );
        let chars = page(&["². A footnote", "3 Next footnote"], 9, 0.0);
        assert_eq!(
            note_text(&chars, Some(96.0), Some("2"), 700),
            "². A footnote"
        );
    }

    #[test]
    fn entry_at_the_destination_bottom_and_no_destination_are_supported() {
        let chars = page(&["[1] First entry", "[2] Second entry"], 9, 0.0);
        assert_eq!(
            note_text(&chars, Some(112.0), Some("1"), 700),
            "[1] First entry"
        );
        assert_eq!(note_text(&chars, None, Some("2"), 700), "[2] Second entry");
        assert_eq!(note_text(&chars, Some(f32::NAN), Some("1"), 700), "");
        assert_eq!(note_text(&chars, None, Some("1"), 0), "");
    }

    #[test]
    fn initials_volume_and_year_continuations_do_not_end_a_reference() {
        let chars = page(
            &[
                "[1] First author,",
                "A. Second author, Physical Review",
                "A 99 (2019) 010101.",
                "(2026) https://example.org.",
                "[2] Next entry",
            ],
            9,
            0.0,
        );
        assert_eq!(
            pdf_note_text(&chars, Some(96.0), Some("1"), 700),
            "[1] First author, A. Second author, Physical Review A 99 (2019) 010101. (2026) https://example.org."
        );
        let chars = page(
            &["1. A footnote", "A normal continuation", "2. Next footnote"],
            9,
            0.0,
        );
        assert_eq!(
            pdf_note_text(&chars, Some(96.0), Some("1"), 700),
            "1. A footnote A normal continuation"
        );
    }

    #[test]
    fn a_short_opening_does_not_discard_indented_continuations() {
        let mut chars = Vec::new();
        positioned(&mut chars, "[1] A", 50.0, 100.0, 0);
        positioned(&mut chars, "[11] Other column", 320.0, 100.0, 0);
        positioned(&mut chars, "indented continuation.", 90.0, 111.0, 1);
        positioned(&mut chars, "other continuation.", 320.0, 111.0, 1);
        positioned(&mut chars, "[2] Next", 50.0, 122.0, 2);
        assert_eq!(
            pdf_note_text(&chars, Some(96.0), Some("1"), 700),
            "[1] A indented continuation."
        );
        assert_eq!(
            pdf_note_text(&chars, Some(96.0), Some("11"), 700),
            "[11] Other column other continuation."
        );
    }

    #[test]
    fn dates_are_prose_for_parenthesized_and_plain_footnotes() {
        for (first, next, expected) in [
            (
                "(1) A footnote",
                "(2) Next footnote",
                "(1) A footnote (2026) An event. 2026 was memorable.",
            ),
            (
                "1. A footnote",
                "2. Next footnote",
                "1. A footnote (2026) An event. 2026 was memorable.",
            ),
        ] {
            let chars = page(
                &[first, "(2026) An event.", "2026 was memorable.", next],
                9,
                0.0,
            );
            assert_eq!(note_text(&chars, Some(96.0), Some("1"), 700), expected);
        }
    }

    #[test]
    fn other_engines_keep_logical_rtl_order_and_actual_text_clusters() {
        let mut chars = page(&["1. שלום עולם", "2. Next"], 9, 0.0);
        for ch in chars.iter_mut().filter(|ch| ch.line == 0) {
            ch.rect.x = 500.0 - ch.rect.x;
        }
        assert_eq!(
            note_text(&chars, Some(96.0), Some("1"), 700),
            "1. שלום עולם"
        );
        let mut chars = Vec::new();
        positioned(&mut chars, "[1] ", 50.0, 100.0, 0);
        for ch in "office".chars() {
            chars.push(TextChar {
                ch,
                rect: RectPt {
                    x: 70.0,
                    y: 100.0,
                    w: 30.0,
                    h: 9.0,
                },
                line: 0,
                vertical: false,
            });
        }
        assert_eq!(
            pdf_note_text(&chars, Some(96.0), Some("1"), 700),
            "[1] office"
        );
    }

    #[test]
    fn long_notes_are_cut_and_hyphens_join() {
        let chars = page(&["A hyphen-", "ated word and more words"], 9, 0.0);
        assert_eq!(
            note_text(&chars, None, None, 500),
            "A hyphenated word and more words"
        );
        assert_eq!(note_text(&chars, None, None, 8), "A hyphen…");
        assert_eq!(note_text(&chars, Some(900.0), None, 500), "");
    }
}

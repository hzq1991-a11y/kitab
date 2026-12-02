// SPDX-License-Identifier: AGPL-3.0-or-later

//! AsciiDoc tables: `|===` (and `!===` nested), `,===` CSV and `:===` DSV,
//! with `cols` (count, alignment, styles, `3*` repeats), header rows (the
//! `header` option, or implicit: a first line followed by a blank one),
//! column spans (`2+|`) and cell styles (`a|`, `h|`, `m|`, `e|`, `s|`).
//! Row spans are not drawn: the cell takes its first row only.

use super::{Attrs, Ctx, Line, inline};
use crate::model::*;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum CellStyle {
    #[default]
    Default,
    Header,
    Mono,
    Emphasis,
    Strong,
    Literal,
}

struct Col {
    align: Align,
    style: CellStyle,
}

struct Cell {
    text: String,
    span: usize,
    repeat: usize,
    style: Option<CellStyle>,
}

pub(super) fn parse(cx: &mut Ctx, open: &str, lines: &[Line], attrs: &Attrs) -> Block {
    let format = attrs.named.get("format").map(|f| f.to_ascii_lowercase());
    let sep_attr = attrs.named.get("separator").and_then(|s| s.chars().next());
    let first = open.chars().next().unwrap_or('|');
    let (kind, sep) = match (format.as_deref(), first) {
        (Some("csv"), _) | (None, ',') => ('c', sep_attr.unwrap_or(',')),
        (Some("tsv"), _) => ('c', sep_attr.unwrap_or('\t')),
        (Some("dsv"), _) | (None, ':') => ('d', sep_attr.unwrap_or(':')),
        _ => (
            'p',
            sep_attr.unwrap_or(if first == '!' { '!' } else { '|' }),
        ),
    };
    let mut cols = attrs
        .named
        .get("cols")
        .map(|c| cols_spec(c))
        .unwrap_or_default();
    // A header row: asked for, or implied by a blank line after the first.
    let first_line = lines.iter().position(|l| !l.text.trim().is_empty());
    let implicit = first_line == Some(0)
        && lines.get(1).is_some_and(|l| l.text.trim().is_empty())
        && lines.len() > 2;
    let header = attrs.has_option("header") || (implicit && !attrs.has_option("noheader"));

    let rows: Vec<Vec<Cell>> = match kind {
        'p' => {
            let (cells, first_count) = psv_cells(lines, sep);
            if cols.is_empty() {
                cols = (0..first_count.max(1))
                    .map(|_| Col {
                        align: Align::None,
                        style: CellStyle::Default,
                    })
                    .collect();
            }
            rows_of(cells, cols.len())
        }
        _ => {
            let rows: Vec<Vec<Cell>> = lines
                .iter()
                .filter(|l| !l.text.trim().is_empty())
                .map(|l| {
                    let fields = if kind == 'c' {
                        csv_fields(l.text, sep)
                    } else {
                        dsv_fields(l.text, sep)
                    };
                    fields
                        .into_iter()
                        .map(|text| Cell {
                            text,
                            span: 1,
                            repeat: 1,
                            style: None,
                        })
                        .collect()
                })
                .collect();
            if cols.is_empty() {
                let n = rows.first().map_or(1, Vec::len).max(1);
                cols = (0..n)
                    .map(|_| Col {
                        align: Align::None,
                        style: CellStyle::Default,
                    })
                    .collect();
            }
            rows
        }
    };

    let mut out_rows: Vec<Vec<Inlines>> = Vec::new();
    for row in rows {
        let mut cells: Vec<Inlines> = Vec::new();
        for cell in row {
            for _ in 0..cell.repeat.max(1) {
                let col = cols.get(cells.len());
                let style = cell.style.or(col.map(|c| c.style)).unwrap_or_default();
                cells.push(cell_inlines(cx, &cell.text, style));
                for _ in 1..cell.span {
                    cells.push(Vec::new());
                }
            }
        }
        cells.truncate(cols.len().max(1));
        out_rows.push(cells);
    }
    let head = if header && !out_rows.is_empty() {
        out_rows.remove(0)
    } else {
        Vec::new()
    };
    Block::Table {
        aligns: cols.iter().map(|c| c.align).collect(),
        head,
        rows: out_rows,
    }
}

fn cell_inlines(cx: &mut Ctx, text: &str, style: CellStyle) -> Inlines {
    let text = text.trim();
    // Blocks in a cell (`a|`) show as their text, lines joined.
    let joined = text
        .split('\n')
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let base = match style {
        CellStyle::Header | CellStyle::Strong => SpanStyle {
            bold: true,
            ..Default::default()
        },
        CellStyle::Emphasis => SpanStyle {
            italic: true,
            ..Default::default()
        },
        CellStyle::Mono => SpanStyle {
            code: true,
            ..Default::default()
        },
        CellStyle::Literal => {
            return vec![Inline::Text {
                text: joined,
                style: SpanStyle {
                    code: true,
                    ..Default::default()
                },
                link: None,
            }];
        }
        CellStyle::Default => SpanStyle::default(),
    };
    inline::parse(cx, &joined, false, base)
}

/// `cols="1,2,3"`, `cols="3*"`, `cols="<,^,>"`, `cols="2a,1m"`.
fn cols_spec(spec: &str) -> Vec<Col> {
    let spec = spec.trim();
    // "3" alone means three equal columns.
    if let Ok(n) = spec.parse::<usize>() {
        return (0..n.min(256))
            .map(|_| Col {
                align: Align::None,
                style: CellStyle::Default,
            })
            .collect();
    }
    let mut out = Vec::new();
    for part in spec.split([',', ';']) {
        let part = part.trim();
        let (repeat, rest) = match part.split_once('*') {
            Some((n, r)) => (n.trim().parse::<usize>().unwrap_or(1), r),
            None => (1, part),
        };
        let align = if rest.contains('^') && !rest.starts_with('.') {
            Align::Center
        } else if rest.starts_with('>') {
            Align::Right
        } else if rest.starts_with('<') {
            Align::Left
        } else {
            Align::None
        };
        let style = style_letter(rest.chars().last()).unwrap_or_default();
        for _ in 0..repeat.min(256) {
            out.push(Col { align, style });
        }
        if out.len() >= 256 {
            break;
        }
    }
    out
}

fn style_letter(c: Option<char>) -> Option<CellStyle> {
    Some(match c? {
        'h' => CellStyle::Header,
        'm' => CellStyle::Mono,
        'e' => CellStyle::Emphasis,
        's' => CellStyle::Strong,
        'l' => CellStyle::Literal,
        'a' | 'd' | 'v' => CellStyle::Default,
        _ => return None,
    })
}

/// A cell specifier before a separator: `2+`, `3*`, `^`, `.^`, `a`, `2+^h`.
fn cell_spec(token: &str) -> Option<(usize, usize, Option<CellStyle>)> {
    if token.is_empty() {
        return None;
    }
    let b = token.as_bytes();
    let mut i = 0;
    let mut span = 1;
    let mut repeat = 1;
    let digits = |from: usize| b[from..].iter().take_while(|c| c.is_ascii_digit()).count();
    // Spans: N+ (columns), .N+ (rows), N.M+; or N* (repeat).
    let n = digits(i);
    if n > 0 {
        let value: usize = token[i..i + n].parse().ok()?;
        i += n;
        if b.get(i) == Some(&b'.') {
            i += 1;
            i += digits(i);
            if b.get(i) != Some(&b'+') {
                return None;
            }
            span = value;
            i += 1;
        } else if b.get(i) == Some(&b'+') {
            span = value;
            i += 1;
        } else if b.get(i) == Some(&b'*') {
            repeat = value;
            i += 1;
        } else {
            return None;
        }
    } else if b.get(i) == Some(&b'.') && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
        i += 1;
        i += digits(i);
        if b.get(i) != Some(&b'+') {
            return None;
        }
        i += 1;
    }
    // Alignment: [<^>] then .[<^>].
    if matches!(b.get(i), Some(b'<' | b'^' | b'>')) {
        i += 1;
    }
    if b.get(i) == Some(&b'.') && matches!(b.get(i + 1), Some(b'<' | b'^' | b'>')) {
        i += 2;
    }
    let mut style = None;
    if let Some(c) = b.get(i).copied() {
        style = Some(style_letter(Some(c as char))?);
        i += 1;
    }
    (i == b.len()).then_some((span.clamp(1, 256), repeat.clamp(1, 256), style))
}

/// The cells of a PSV table, and how many start on its first line.
fn psv_cells(lines: &[Line], sep: char) -> (Vec<Cell>, usize) {
    let text = lines.iter().map(|l| l.text).collect::<Vec<_>>().join("\n");
    let first_line_end = {
        let start = text.len() - text.trim_start_matches('\n').len();
        text[start..].find('\n').map_or(text.len(), |e| start + e)
    };
    let mut cells: Vec<Cell> = Vec::new();
    let mut first_count = 0;
    let mut current: Option<Cell> = None;
    let mut seg_start = 0;
    let mut chars = text.char_indices().peekable();
    let mut escaped_text = String::new();
    while let Some((i, c)) = chars.next() {
        if c == '\\' && chars.peek().is_some_and(|(_, n)| *n == sep) {
            // `\|` is a literal separator: keep it in the text.
            escaped_text.push_str(&text[seg_start..i]);
            escaped_text.push(sep);
            let (j, _) = chars.next().unwrap_or((i, sep));
            seg_start = j + sep.len_utf8();
            continue;
        }
        if c != sep {
            continue;
        }
        let mut segment = std::mem::take(&mut escaped_text);
        segment.push_str(&text[seg_start..i]);
        // The specifier for the new cell ends the previous segment.
        let cut = segment.rfind(char::is_whitespace).map_or(0, |w| {
            w + segment[w..].chars().next().map_or(1, char::len_utf8)
        });
        // A specifier starts a line or follows a space: in `|a|b|` the `a`
        // is a cell, not a style.
        let spec = (cut > 0 || current.is_none())
            .then(|| cell_spec(&segment[cut..]))
            .flatten();
        let (body, spec) = match spec {
            Some(spec) => (segment[..cut].to_string(), Some(spec)),
            None => (segment.clone(), None),
        };
        if let Some(mut cell) = current.take() {
            cell.text = body;
            cells.push(cell);
        }
        let (span, repeat, style) = spec.unwrap_or((1, 1, None));
        current = Some(Cell {
            text: String::new(),
            span,
            repeat,
            style,
        });
        if i < first_line_end {
            first_count += span * repeat;
        }
        seg_start = i + sep.len_utf8();
    }
    if let Some(mut cell) = current.take() {
        let mut tail = std::mem::take(&mut escaped_text);
        tail.push_str(&text[seg_start..]);
        cell.text = tail;
        cells.push(cell);
    }
    (cells, first_count)
}

/// Cells into rows of `width` columns (a span takes several).
fn rows_of(cells: Vec<Cell>, width: usize) -> Vec<Vec<Cell>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut used = 0;
    for cell in cells {
        used += cell.span * cell.repeat;
        row.push(cell);
        if used >= width {
            rows.push(std::mem::take(&mut row));
            used = 0;
        }
    }
    if !row.is_empty() {
        rows.push(row);
    }
    rows
}

/// One CSV record: separators inside double quotes don't split, `""` is a quote.
fn csv_fields(line: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if quoted && chars.peek() == Some(&'"') => {
                field.push('"');
                chars.next();
            }
            '"' if quoted => quoted = false,
            '"' if field.trim().is_empty() => {
                field.clear();
                quoted = true;
            }
            c if c == sep && !quoted => out.push(std::mem::take(&mut field).trim().to_string()),
            c => field.push(c),
        }
    }
    out.push(field.trim().to_string());
    out
}

/// One DSV record: `\:` is a literal separator.
fn dsv_fields(line: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut field = String::new();
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&sep) {
            field.push(sep);
            chars.next();
        } else if c == sep {
            out.push(std::mem::take(&mut field).trim().to_string());
        } else {
            field.push(c);
        }
    }
    out.push(field.trim().to_string());
    out
}

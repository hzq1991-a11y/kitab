// SPDX-License-Identifier: AGPL-3.0-or-later

//! Pure, bounded print imposition. Coordinates are physical-paper points
//! (72 points per inch), with the origin at the paper's upper-left corner.
//! No document or printer state is consulted and no page selection is done here.

use crate::PageSize;

pub const MAX_INPUT_PAGES: usize = 100_000;
pub const MAX_SHEETS: usize = 10_000;
pub const MAX_PLACEMENTS: usize = 100_000;
pub const MAX_PAPER_PT: f32 = 14_400.0;
pub const MAX_PAGE_PT: f32 = 1_000_000.0;
const MIN_PT: f32 = 0.001;
const MAX_MARKS: usize = 500_000;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub fn right(self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    pub fn intersection(self, other: Self) -> Option<Self> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let w = self.right().min(other.right()) - x;
        let h = self.bottom().min(other.bottom()) - y;
        (w > 0.0 && h > 0.0).then_some(Self { x, y, w, h })
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PaperGeometry {
    pub width_pt: f32,
    pub height_pt: f32,
    pub printable: Rect,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrintMode {
    #[default]
    Size,
    Nup,
    Booklet,
    Poster,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Scaling {
    #[default]
    Fit,
    Actual,
    Shrink,
    /// 100 is actual size, 50 is half size.
    Percent(f32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PageOrder {
    #[default]
    Horizontal,
    /// Right-to-left within each row; rows remain top-to-bottom.
    HorizontalReverse,
    Vertical,
    /// Bottom-to-top within each column; columns remain left-to-right.
    VerticalReverse,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Binding {
    #[default]
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BookletSide {
    #[default]
    Both,
    Front,
    Back,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PrintSettings {
    pub mode: PrintMode,
    pub scaling: Scaling,
    pub auto_rotate: bool,
    pub center: bool,
    pub grayscale: bool,
    /// The output quality. Preview may pass a lower dpi to `render_band`.
    pub dpi: u32,
    /// Additional inset from the printer's printable rectangle.
    pub margin_pt: f32,
    pub gutter_pt: f32,
    pub border: bool,
    pub nup: u32,
    pub order: PageOrder,
    pub binding: Binding,
    pub booklet_side: BookletSide,
    /// Poster scale: 100 is actual size.
    pub poster_percent: f32,
    pub overlap_pt: f32,
    pub cut_marks: bool,
    /// Poster labels: source page, column/columns, row/rows. A small label
    /// strip is reserved above the poster image, so labels never cover it.
    pub labels: bool,
}

impl Default for PrintSettings {
    fn default() -> Self {
        Self {
            mode: PrintMode::Size,
            scaling: Scaling::Fit,
            auto_rotate: true,
            center: true,
            grayscale: false,
            dpi: 300,
            margin_pt: 0.0,
            gutter_pt: 0.0,
            border: false,
            nup: 2,
            order: PageOrder::Horizontal,
            binding: Binding::Left,
            booklet_side: BookletSide::Both,
            poster_percent: 100.0,
            overlap_pt: 0.0,
            cut_marks: false,
            labels: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PrintPlan {
    pub paper: PaperGeometry,
    /// Each entry is one output paper face. Booklet `Both` alternates front
    /// and back; an all-blank back is intentionally retained.
    pub sheets: Vec<Sheet>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sheet {
    pub placements: Vec<Placement>,
    pub marks: Vec<Mark>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Placement {
    /// Original 0-based source page number, never an index into the subset.
    pub page: u32,
    pub page_size: PageSize,
    /// Clockwise degrees; currently 0 or 90.
    pub rotation: u16,
    /// Physical output points per source point, independent of raster dpi.
    pub scale: f32,
    /// The complete rotated/scaled page on the sheet. This may extend beyond
    /// `clip`, or have a negative origin (actual-size and poster printing).
    pub rect: Rect,
    /// Visible physical-paper rectangle, not a source-page rectangle.
    pub clip: Rect,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Mark {
    Line {
        from: (f32, f32),
        to: (f32, f32),
        width_pt: f32,
    },
    /// Small original bitmap lettering, not a dependency on a system font.
    /// Planner-generated text contains only digits and `:/,`.
    Label {
        at: (f32, f32),
        text: String,
        height_pt: f32,
    },
}

fn positive(value: f32, max: f32) -> bool {
    value.is_finite() && (MIN_PT..=max).contains(&value)
}

pub(crate) fn validate_paper(paper: PaperGeometry) -> Result<(), String> {
    if !positive(paper.width_pt, MAX_PAPER_PT) || !positive(paper.height_pt, MAX_PAPER_PT) {
        return Err("paper dimensions must be finite and between 0.001 and 14400 pt".into());
    }
    let p = paper.printable;
    if !p.x.is_finite()
        || !p.y.is_finite()
        || p.x < 0.0
        || p.y < 0.0
        || !positive(p.w, MAX_PAPER_PT)
        || !positive(p.h, MAX_PAPER_PT)
        || p.right() as f64 > paper.width_pt as f64 + 0.001
        || p.bottom() as f64 > paper.height_pt as f64 + 0.001
    {
        return Err("printable rectangle must be finite, positive and inside the paper".into());
    }
    Ok(())
}

pub(crate) fn validate_settings(settings: &PrintSettings) -> Result<(), String> {
    if !matches!(settings.dpi, 150 | 300 | 600) {
        return Err("print dpi must be 150, 300 or 600".into());
    }
    if !matches!(settings.nup, 2 | 4 | 6 | 9 | 16) {
        return Err("pages per sheet must be 2, 4, 6, 9 or 16".into());
    }
    for (name, value) in [
        ("margin", settings.margin_pt),
        ("gutter", settings.gutter_pt),
        ("overlap", settings.overlap_pt),
    ] {
        if !value.is_finite() || !(0.0..=MAX_PAPER_PT).contains(&value) {
            return Err(format!("{name} must be finite and between 0 and 14400 pt"));
        }
    }
    if let Scaling::Percent(value) = settings.scaling {
        validate_percent(value)?;
    }
    validate_percent(settings.poster_percent)
}

fn validate_percent(value: f32) -> Result<(), String> {
    if !value.is_finite() || !(0.01..=10_000.0).contains(&value) {
        return Err("print percentage must be finite and between 0.01 and 10000".into());
    }
    Ok(())
}

fn reserve<T>(items: &mut Vec<T>, count: usize) -> Result<(), String> {
    items
        .try_reserve_exact(count)
        .map_err(|_| "not enough memory for print layout".into())
}

fn usable(paper: PaperGeometry, settings: &PrintSettings) -> Result<Rect, String> {
    let p = paper.printable;
    let margin = settings.margin_pt;
    let result = Rect {
        x: p.x + margin,
        y: p.y + margin,
        w: p.w - 2.0 * margin,
        h: p.h - 2.0 * margin,
    };
    if !positive(result.w, MAX_PAPER_PT) || !positive(result.h, MAX_PAPER_PT) {
        return Err("margins leave no printable area".into());
    }
    Ok(result)
}

fn slot(index: usize, cols: usize, rows: usize, order: PageOrder) -> (usize, usize) {
    match order {
        PageOrder::Horizontal => (index % cols, index / cols),
        PageOrder::HorizontalReverse => (cols - 1 - index % cols, index / cols),
        PageOrder::Vertical => (index / rows, index % rows),
        PageOrder::VerticalReverse => (index / rows, rows - 1 - index % rows),
    }
}

fn grid_cell(area: Rect, cols: usize, rows: usize, gutter: f32) -> Result<Rect, String> {
    let w = (area.w as f64 - (cols - 1) as f64 * gutter as f64) / cols as f64;
    let h = (area.h as f64 - (rows - 1) as f64 * gutter as f64) / rows as f64;
    if w < MIN_PT as f64 || h < MIN_PT as f64 {
        return Err("gutters leave no room for pages".into());
    }
    Ok(Rect {
        x: area.x,
        y: area.y,
        w: w as f32,
        h: h as f32,
    })
}

fn at_cell(cell: Rect, col: usize, row: usize, gutter: f32) -> Rect {
    Rect {
        x: (cell.x as f64 + col as f64 * (cell.w as f64 + gutter as f64)) as f32,
        y: (cell.y as f64 + row as f64 * (cell.h as f64 + gutter as f64)) as f32,
        ..cell
    }
}

fn fit_scale(size: PageSize, area: Rect, rotated: bool) -> f64 {
    let (w, h) = if rotated {
        (size.h, size.w)
    } else {
        (size.w, size.h)
    };
    (area.w as f64 / w as f64).min(area.h as f64 / h as f64)
}

fn fitted(page: (u32, PageSize), area: Rect, settings: &PrintSettings, fit: bool) -> Placement {
    let (page, page_size) = page;
    let normal = fit_scale(page_size, area, false);
    let turned = fit_scale(page_size, area, true);
    let rotate = settings.auto_rotate && turned > normal * (1.0 + 1e-7);
    let fit_factor = if rotate { turned } else { normal };
    let factor = if fit {
        fit_factor
    } else {
        match settings.scaling {
            Scaling::Fit => fit_factor,
            Scaling::Actual => 1.0,
            Scaling::Shrink => fit_factor.min(1.0),
            Scaling::Percent(percent) => percent as f64 / 100.0,
        }
    } as f32;
    let (w, h) = if rotate {
        (page_size.h * factor, page_size.w * factor)
    } else {
        (page_size.w * factor, page_size.h * factor)
    };
    Placement {
        page,
        page_size,
        rotation: if rotate { 90 } else { 0 },
        scale: factor,
        rect: Rect {
            x: area.x
                + if settings.center {
                    (area.w - w) * 0.5
                } else {
                    0.0
                },
            y: area.y
                + if settings.center {
                    (area.h - h) * 0.5
                } else {
                    0.0
                },
            w,
            h,
        },
        clip: area,
    }
}

fn line(sheet: &mut Sheet, from: (f32, f32), to: (f32, f32)) {
    sheet.marks.push(Mark::Line {
        from,
        to,
        width_pt: 0.5,
    });
}

fn border(sheet: &mut Sheet, rect: Rect) {
    line(sheet, (rect.x, rect.y), (rect.right(), rect.y));
    line(sheet, (rect.right(), rect.y), (rect.right(), rect.bottom()));
    line(
        sheet,
        (rect.right(), rect.bottom()),
        (rect.x, rect.bottom()),
    );
    line(sheet, (rect.x, rect.bottom()), (rect.x, rect.y));
}

fn append(sheet: &mut Sheet, placement: Placement, draw_border: bool) {
    if draw_border {
        if let Some(visible) = placement.rect.intersection(placement.clip) {
            border(sheet, visible);
        }
    }
    sheet.placements.push(placement);
}

fn sheet(capacity: usize, marks: usize) -> Result<Sheet, String> {
    let mut result = Sheet::default();
    reserve(&mut result.placements, capacity)?;
    reserve(&mut result.marks, marks)?;
    Ok(result)
}

/// Plan common print layouts, without rendering. N-up and booklet always fit
/// each source page into its own cell; `scaling` applies only to Size mode.
/// Poster uses `poster_percent`, retaining page geometry across overlapping
/// tiles. Blank booklet slots have no placement, but their paper face remains.
pub fn plan(
    pages: &[(u32, PageSize)],
    paper: PaperGeometry,
    settings: &PrintSettings,
) -> Result<PrintPlan, String> {
    validate_paper(paper)?;
    validate_settings(settings)?;
    if pages.is_empty() {
        return Err("there are no pages to print".into());
    }
    if pages.len() > MAX_INPUT_PAGES {
        return Err("print job exceeds the 100000 input page budget".into());
    }
    for &(_, size) in pages {
        if !positive(size.w, MAX_PAGE_PT) || !positive(size.h, MAX_PAGE_PT) {
            return Err("page dimensions must be finite and between 0.001 and 1000000 pt".into());
        }
    }
    let area = usable(paper, settings)?;
    let mut sheets = Vec::new();
    match settings.mode {
        PrintMode::Size => {
            check_budget(pages.len(), pages.len(), pages.len().saturating_mul(4))?;
            reserve(&mut sheets, pages.len())?;
            for &page in pages {
                let mut out = sheet(1, 4)?;
                append(
                    &mut out,
                    fitted(page, area, settings, false),
                    settings.border,
                );
                sheets.push(out);
            }
        }
        PrintMode::Nup => {
            let count = settings.nup as usize;
            let (long, short) = match count {
                2 => (2, 1),
                4 => (2, 2),
                6 => (3, 2),
                9 => (3, 3),
                16 => (4, 4),
                _ => unreachable!("validated n-up"),
            };
            let (cols, rows) = if area.w >= area.h {
                (long, short)
            } else {
                (short, long)
            };
            let cell = grid_cell(area, cols, rows, settings.gutter_pt)?;
            let count_sheets = pages.len().div_ceil(count);
            check_budget(count_sheets, pages.len(), pages.len().saturating_mul(4))?;
            reserve(&mut sheets, count_sheets)?;
            for chunk in pages.chunks(count) {
                let mut out = sheet(chunk.len(), chunk.len() * 4)?;
                for (index, &page) in chunk.iter().enumerate() {
                    let (col, row) = slot(index, cols, rows, settings.order);
                    let area = at_cell(cell, col, row, settings.gutter_pt);
                    append(
                        &mut out,
                        fitted(page, area, settings, true),
                        settings.border,
                    );
                }
                sheets.push(out);
            }
        }
        PrintMode::Booklet => {
            let padded = pages.len().div_ceil(4) * 4;
            let faces = if settings.booklet_side == BookletSide::Both {
                padded / 2
            } else {
                padded / 4
            };
            check_budget(faces, pages.len(), pages.len().saturating_mul(4))?;
            // A booklet folds at the physical paper's centre, not the centre
            // of an asymmetric printable rectangle. Use equal safe margins so
            // the two pages and both faces align with that same fold.
            let horizontal_inset = area.x.max(paper.width_pt - area.right());
            let vertical_inset = area.y.max(paper.height_pt - area.bottom());
            let area = Rect {
                x: horizontal_inset,
                y: vertical_inset,
                w: paper.width_pt - horizontal_inset * 2.0,
                h: paper.height_pt - vertical_inset * 2.0,
            };
            if area.w < MIN_PT || area.h < MIN_PT {
                return Err("printer margins leave no symmetric booklet area".into());
            }
            let cell = grid_cell(area, 2, 1, settings.gutter_pt)?;
            // Every page must keep its binding edge vertical and its top up.
            // Auto rotation is a sheet-orientation choice in Booklet, never an
            // independent rotation of whichever source page happens to fit.
            let booklet_settings = PrintSettings {
                auto_rotate: false,
                ..settings.clone()
            };
            reserve(&mut sheets, faces)?;
            for index in 0..padded / 4 {
                let front = [padded - 1 - 2 * index, 2 * index];
                let back = [2 * index + 1, padded - 2 - 2 * index];
                for (side, mut pair) in [(BookletSide::Front, front), (BookletSide::Back, back)] {
                    if settings.booklet_side != BookletSide::Both && settings.booklet_side != side {
                        continue;
                    }
                    if settings.binding == Binding::Right {
                        pair.swap(0, 1);
                    }
                    let mut out = sheet(2, 8)?;
                    for (col, source) in pair.into_iter().enumerate() {
                        if let Some(&page) = pages.get(source) {
                            let area = at_cell(cell, col, 0, settings.gutter_pt);
                            append(
                                &mut out,
                                fitted(page, area, &booklet_settings, true),
                                settings.border,
                            );
                        }
                    }
                    sheets.push(out);
                }
            }
        }
        PrintMode::Poster => {
            plan_posters(pages, area, settings, &mut sheets)?;
        }
    }
    Ok(PrintPlan { paper, sheets })
}

fn check_budget(sheets: usize, placements: usize, marks: usize) -> Result<(), String> {
    if sheets > MAX_SHEETS || placements > MAX_PLACEMENTS || marks > MAX_MARKS {
        return Err("print layout exceeds its sheet, placement or mark budget".into());
    }
    Ok(())
}

fn tile_count(span: f64, size: f64, overlap: f64) -> Result<usize, String> {
    let count = if span <= size {
        1.0
    } else {
        ((span - size) / (size - overlap)).ceil() + 1.0
    };
    if !count.is_finite() || count > MAX_SHEETS as f64 {
        return Err("poster exceeds the 10000 sheet budget".into());
    }
    Ok(count as usize)
}

fn poster_grid(
    size: PageSize,
    scale: f32,
    area: Rect,
    overlap: f32,
    rotate: bool,
) -> Result<(usize, usize), String> {
    let (w, h) = if rotate {
        (size.h, size.w)
    } else {
        (size.w, size.h)
    };
    // Match the f32 page transform used for placements and source rendering;
    // multiplying in f64 first could turn an exact one-tile edge into two.
    let cols = tile_count((w * scale) as f64, area.w as f64, overlap as f64)?;
    let rows = tile_count((h * scale) as f64, area.h as f64, overlap as f64)?;
    if cols.checked_mul(rows).is_none_or(|n| n > MAX_SHEETS) {
        return Err("poster exceeds the 10000 sheet budget".into());
    }
    Ok((cols, rows))
}

fn poster_shape(
    size: PageSize,
    scale: f32,
    area: Rect,
    settings: &PrintSettings,
) -> Result<(usize, usize, bool), String> {
    let normal = poster_grid(size, scale, area, settings.overlap_pt, false);
    if !settings.auto_rotate {
        return normal.map(|(cols, rows)| (cols, rows, false));
    }
    let turned = poster_grid(size, scale, area, settings.overlap_pt, true);
    match (normal, turned) {
        (Ok((nc, nr)), Ok((tc, tr))) => {
            let rotate = tc * tr < nc * nr
                || (tc * tr == nc * nr
                    && fit_scale(size, area, true) > fit_scale(size, area, false) * (1.0 + 1e-7));
            Ok(if rotate {
                (tc, tr, true)
            } else {
                (nc, nr, false)
            })
        }
        (Ok((cols, rows)), Err(_)) => Ok((cols, rows, false)),
        (Err(_), Ok((cols, rows))) => Ok((cols, rows, true)),
        (Err(error), Err(_)) => Err(error),
    }
}

fn plan_posters(
    pages: &[(u32, PageSize)],
    mut area: Rect,
    settings: &PrintSettings,
    sheets: &mut Vec<Sheet>,
) -> Result<(), String> {
    let label_origin = (area.x, area.y + 1.0);
    if settings.labels {
        area.y += 12.0;
        area.h -= 12.0;
        if area.h < MIN_PT {
            return Err("poster labels leave no printable image area".into());
        }
    }
    if settings.overlap_pt >= area.w || settings.overlap_pt >= area.h {
        return Err("poster overlap must be smaller than both tile dimensions".into());
    }
    let scale = settings.poster_percent / 100.0;
    // Preflight *every* page before allocating the output. A malicious page
    // size, tiny tile step or huge percentage cannot create millions of sheets.
    let mut total = 0usize;
    for &(_, size) in pages {
        let (cols, rows, _) = poster_shape(size, scale, area, settings)?;
        total = total
            .checked_add(cols * rows)
            .ok_or("poster sheet count overflow")?;
        check_budget(total, total, total.saturating_mul(13))?;
    }
    reserve(sheets, total)?;
    for &(page, page_size) in pages {
        let (cols, rows, rotate) = poster_shape(page_size, scale, area, settings)?;
        let (w, h) = if rotate {
            (page_size.h * scale, page_size.w * scale)
        } else {
            (page_size.w * scale, page_size.h * scale)
        };
        let x = area.x
            + if settings.center && w < area.w {
                (area.w - w) * 0.5
            } else {
                0.0
            };
        let y = area.y
            + if settings.center && h < area.h {
                (area.h - h) * 0.5
            } else {
                0.0
            };
        for index in 0..cols * rows {
            let (col, row) = slot(index, cols, rows, settings.order);
            let mut out = sheet(1, 13)?;
            let placement = Placement {
                page,
                page_size,
                rotation: if rotate { 90 } else { 0 },
                scale,
                rect: Rect {
                    x: (x as f64 - col as f64 * (area.w as f64 - settings.overlap_pt as f64))
                        as f32,
                    y: (y as f64 - row as f64 * (area.h as f64 - settings.overlap_pt as f64))
                        as f32,
                    w,
                    h,
                },
                clip: area,
            };
            append(&mut out, placement, settings.border);
            if settings.cut_marks {
                // Neighbouring sheets share a cut line halfway through their
                // overlap. Marks are drawn at that line on the physical sheet.
                let half = settings.overlap_pt * 0.5;
                let trim = Rect {
                    x: area.x + if col > 0 { half } else { 0.0 },
                    y: area.y + if row > 0 { half } else { 0.0 },
                    w: area.w
                        - if col > 0 { half } else { 0.0 }
                        - if col + 1 < cols { half } else { 0.0 },
                    h: area.h
                        - if row > 0 { half } else { 0.0 }
                        - if row + 1 < rows { half } else { 0.0 },
                };
                let length = 6.0_f32.min(trim.w * 0.25).min(trim.h * 0.25);
                for (cx, sx) in [(trim.x, 1.0), (trim.right(), -1.0)] {
                    for (cy, sy) in [(trim.y, 1.0), (trim.bottom(), -1.0)] {
                        line(&mut out, (cx, cy), (cx + sx * length, cy));
                        line(&mut out, (cx, cy), (cx, cy + sy * length));
                    }
                }
            }
            if settings.labels {
                let text = format!(
                    "{}:{}/{},{}/{}",
                    page as u64 + 1,
                    col + 1,
                    cols,
                    row + 1,
                    rows
                );
                let height_pt = 8.0_f32.min(area.w * 5.0 / (text.len() as f32 * 4.0));
                out.marks.push(Mark::Label {
                    at: label_origin,
                    text,
                    height_pt,
                });
            }
            sheets.push(out);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paper(w: f32, h: f32) -> PaperGeometry {
        PaperGeometry {
            width_pt: w,
            height_pt: h,
            printable: Rect {
                x: 0.0,
                y: 0.0,
                w,
                h,
            },
        }
    }

    fn pages(count: u32, w: f32, h: f32) -> Vec<(u32, PageSize)> {
        (0..count).map(|n| (n, PageSize { w, h })).collect()
    }

    fn close(a: f32, b: f32) {
        assert!((a - b).abs() < 0.002, "{a} != {b}");
    }

    #[test]
    fn fit_respects_asymmetric_printable_area_and_margin() {
        let mut p = paper(600.0, 800.0);
        p.printable = Rect {
            x: 13.5,
            y: 27.25,
            w: 550.0,
            h: 750.0,
        };
        let s = PrintSettings {
            margin_pt: 10.0,
            ..Default::default()
        };
        let out = plan(&pages(1, 200.0, 300.0), p, &s).unwrap();
        let at = out.sheets[0].placements[0];
        close(at.clip.x, 23.5);
        close(at.clip.y, 37.25);
        assert!(at.rect.w <= at.clip.w + 0.002 && at.rect.h <= at.clip.h + 0.002);
        close(at.rect.x + at.rect.w * 0.5, at.clip.x + at.clip.w * 0.5);
    }

    #[test]
    fn actual_size_preserves_scale_and_clips_large_page() {
        let s = PrintSettings {
            scaling: Scaling::Actual,
            auto_rotate: false,
            ..Default::default()
        };
        let out = plan(&pages(1, 700.0, 900.0), paper(600.0, 800.0), &s).unwrap();
        let p = out.sheets[0].placements[0];
        assert_eq!(p.scale, 1.0);
        assert_eq!(p.rect.x, -50.0);
        assert_eq!(p.clip.w, 600.0);
    }

    #[test]
    fn shrink_never_enlarges() {
        let s = PrintSettings {
            scaling: Scaling::Shrink,
            ..Default::default()
        };
        let out = plan(&pages(1, 100.0, 200.0), paper(600.0, 800.0), &s).unwrap();
        assert_eq!(out.sheets[0].placements[0].scale, 1.0);
        let out = plan(&pages(1, 1200.0, 1600.0), paper(600.0, 800.0), &s).unwrap();
        assert_eq!(out.sheets[0].placements[0].scale, 0.5);
    }

    #[test]
    fn percent_and_top_left_position() {
        let s = PrintSettings {
            scaling: Scaling::Percent(125.0),
            center: false,
            auto_rotate: false,
            ..Default::default()
        };
        let out = plan(&pages(1, 100.0, 200.0), paper(600.0, 800.0), &s).unwrap();
        let p = out.sheets[0].placements[0];
        assert_eq!(
            p.rect,
            Rect {
                x: 0.0,
                y: 0.0,
                w: 125.0,
                h: 250.0
            }
        );
    }

    #[test]
    fn mixed_portrait_and_landscape_choose_rotation_independently() {
        let input = [
            (4, PageSize { w: 200.0, h: 400.0 }),
            (17, PageSize { w: 400.0, h: 200.0 }),
        ];
        let out = plan(&input, paper(300.0, 600.0), &Default::default()).unwrap();
        assert_eq!(out.sheets[0].placements[0].rotation, 0);
        assert_eq!(out.sheets[1].placements[0].rotation, 90);
        assert_eq!(out.sheets[1].placements[0].page, 17);
    }

    #[test]
    fn all_supported_nup_counts_fit_and_preserve_subset_order() {
        for count in [2, 4, 6, 9, 16] {
            let s = PrintSettings {
                mode: PrintMode::Nup,
                nup: count,
                gutter_pt: 3.25,
                ..Default::default()
            };
            let out = plan(&pages(count + 1, 200.0, 300.0), paper(600.0, 800.0), &s).unwrap();
            assert_eq!(out.sheets.len(), 2);
            assert_eq!(out.sheets[0].placements.len(), count as usize);
            assert_eq!(out.sheets[1].placements[0].page, count);
            for p in &out.sheets[0].placements {
                assert!(p.rect.w <= p.clip.w + 0.002 && p.rect.h <= p.clip.h + 0.002);
            }
        }
    }

    #[test]
    fn nup_always_fits_even_when_size_mode_says_actual() {
        let s = PrintSettings {
            mode: PrintMode::Nup,
            nup: 4,
            scaling: Scaling::Actual,
            ..Default::default()
        };
        let out = plan(&pages(4, 1000.0, 1000.0), paper(400.0, 400.0), &s).unwrap();
        assert_eq!(out.sheets[0].placements[0].scale, 0.2);
    }

    #[test]
    fn nup_four_orders_have_explicit_direction() {
        for (order, expected) in [
            (
                PageOrder::Horizontal,
                [(0.0, 0.0), (200.0, 0.0), (0.0, 200.0), (200.0, 200.0)],
            ),
            (
                PageOrder::HorizontalReverse,
                [(200.0, 0.0), (0.0, 0.0), (200.0, 200.0), (0.0, 200.0)],
            ),
            (
                PageOrder::Vertical,
                [(0.0, 0.0), (0.0, 200.0), (200.0, 0.0), (200.0, 200.0)],
            ),
            (
                PageOrder::VerticalReverse,
                [(0.0, 200.0), (0.0, 0.0), (200.0, 200.0), (200.0, 0.0)],
            ),
        ] {
            let s = PrintSettings {
                mode: PrintMode::Nup,
                nup: 4,
                order,
                ..Default::default()
            };
            let out = plan(&pages(4, 100.0, 100.0), paper(400.0, 400.0), &s).unwrap();
            for (p, (x, y)) in out.sheets[0].placements.iter().zip(expected) {
                assert_eq!((p.clip.x, p.clip.y), (x, y));
            }
        }
    }

    fn booklet(count: u32, binding: Binding, side: BookletSide) -> PrintPlan {
        let s = PrintSettings {
            mode: PrintMode::Booklet,
            binding,
            booklet_side: side,
            ..Default::default()
        };
        plan(&pages(count, 100.0, 200.0), paper(600.0, 400.0), &s).unwrap()
    }

    fn numbers(out: &PrintPlan) -> Vec<Vec<u32>> {
        out.sheets
            .iter()
            .map(|s| s.placements.iter().map(|p| p.page).collect())
            .collect()
    }

    #[test]
    fn eight_page_left_booklet_front_back_order() {
        assert_eq!(
            numbers(&booklet(8, Binding::Left, BookletSide::Both)),
            vec![vec![7, 0], vec![1, 6], vec![5, 2], vec![3, 4]]
        );
    }

    #[test]
    fn right_binding_mirrors_each_booklet_face() {
        assert_eq!(
            numbers(&booklet(8, Binding::Right, BookletSide::Both)),
            vec![vec![0, 7], vec![6, 1], vec![2, 5], vec![4, 3]]
        );
    }

    #[test]
    fn five_page_booklet_pads_to_eight_without_fake_source_pages() {
        let out = booklet(5, Binding::Left, BookletSide::Both);
        assert_eq!(numbers(&out), vec![vec![0], vec![1], vec![2], vec![3, 4]]);
        assert!(out.sheets[0].placements[0].clip.x > 0.0);
    }

    #[test]
    fn one_page_booklet_retains_blank_back() {
        let out = booklet(1, Binding::Left, BookletSide::Both);
        assert_eq!(out.sheets.len(), 2);
        assert!(out.sheets[1].placements.is_empty());
    }

    #[test]
    fn booklet_single_sided_front_and_back_subsets() {
        assert_eq!(
            numbers(&booklet(8, Binding::Left, BookletSide::Front)),
            vec![vec![7, 0], vec![5, 2]]
        );
        assert_eq!(
            numbers(&booklet(8, Binding::Left, BookletSide::Back)),
            vec![vec![1, 6], vec![3, 4]]
        );
    }

    #[test]
    fn booklet_folds_into_reading_order_for_both_bindings_and_blank_padding() {
        for count in 1..=32u32 {
            for binding in [Binding::Left, Binding::Right] {
                let out = booklet(count, binding, BookletSide::Both);
                let slots = |face: &Sheet| {
                    let mut slots = [None; 2];
                    for p in &face.placements {
                        let col = usize::from(p.clip.x >= out.paper.width_pt * 0.5);
                        slots[col] = Some(p.page);
                        assert_eq!(p.rotation, 0, "booklet pages must stay upright");
                    }
                    slots
                };
                // Read recto/verso from the outer sheet to the centre, then
                // unfold the remaining leaves from centre to outer back.
                let (recto, verso) = match binding {
                    Binding::Left => (1, 0),
                    Binding::Right => (0, 1),
                };
                let mut reading = Vec::new();
                for faces in out.sheets.chunks_exact(2) {
                    reading.push(slots(&faces[0])[recto]);
                    reading.push(slots(&faces[1])[verso]);
                }
                for faces in out.sheets.chunks_exact(2).rev() {
                    reading.push(slots(&faces[1])[1 - verso]);
                    reading.push(slots(&faces[0])[1 - recto]);
                }
                let expected: Vec<_> = (0..(count.div_ceil(4) * 4))
                    .map(|n| (n < count).then_some(n))
                    .collect();
                assert_eq!(reading, expected, "{count} pages, {binding:?}");
                for (side, parity) in [(BookletSide::Front, 0), (BookletSide::Back, 1)] {
                    let separate = booklet(count, binding, side);
                    let expected: Vec<_> =
                        out.sheets.iter().skip(parity).step_by(2).cloned().collect();
                    assert_eq!(separate.sheets, expected);
                }
            }
        }
    }

    #[test]
    fn booklet_keeps_mixed_page_tops_upright_instead_of_rotating_to_fill() {
        let s = PrintSettings {
            mode: PrintMode::Booklet,
            ..Default::default()
        };
        let pages = [
            (0, PageSize { w: 200.0, h: 100.0 }),
            (1, PageSize { w: 100.0, h: 200.0 }),
        ];
        let out = plan(&pages, paper(600.0, 400.0), &s).unwrap();
        for p in out.sheets.iter().flat_map(|s| &s.placements) {
            assert_eq!(p.rotation, 0);
            assert!(p.rect.x >= p.clip.x && p.rect.right() <= p.clip.right() + 0.001);
            assert!(p.rect.y >= p.clip.y && p.rect.bottom() <= p.clip.bottom() + 0.001);
        }
    }

    #[test]
    fn booklet_gutter_straddles_physical_fold_with_asymmetric_driver_margins() {
        let p = PaperGeometry {
            width_pt: 800.0,
            height_pt: 600.0,
            printable: Rect {
                x: 10.0,
                y: 12.0,
                w: 750.0,
                h: 568.0,
            },
        };
        let s = PrintSettings {
            mode: PrintMode::Booklet,
            margin_pt: 6.0,
            gutter_pt: 18.0,
            ..Default::default()
        };
        let out = plan(&pages(8, 100.0, 200.0), p, &s).unwrap();
        for face in &out.sheets {
            let left = face.placements[0].clip;
            let right = face.placements[1].clip;
            close(left.right(), 400.0 - 9.0);
            close(right.x, 400.0 + 9.0);
            close(left.w, right.w);
            close(left.x, p.width_pt - right.right());
            close(left.y, p.height_pt - left.bottom());
            assert!(left.x >= p.printable.x + s.margin_pt);
            assert!(right.right() <= p.printable.right() - s.margin_pt);
        }
    }

    #[test]
    fn poster_tiles_cover_source_and_share_exact_overlap() {
        let s = PrintSettings {
            mode: PrintMode::Poster,
            auto_rotate: false,
            overlap_pt: 20.0,
            center: false,
            ..Default::default()
        };
        let out = plan(&pages(1, 550.0, 350.0), paper(200.0, 200.0), &s).unwrap();
        assert_eq!(out.sheets.len(), 6);
        let first = out.sheets[0].placements[0];
        let next = out.sheets[1].placements[0];
        close(first.clip.w - (first.rect.x - next.rect.x), 20.0);
        let last = out.sheets.last().unwrap().placements[0];
        assert!(-last.rect.x + last.clip.w >= 550.0);
        assert!(-last.rect.y + last.clip.h >= 350.0);
    }

    #[test]
    fn poster_percent_changes_tile_count_and_can_rotate_to_reduce_waste() {
        let s = PrintSettings {
            mode: PrintMode::Poster,
            poster_percent: 200.0,
            ..Default::default()
        };
        let out = plan(&pages(1, 200.0, 100.0), paper(200.0, 400.0), &s).unwrap();
        assert_eq!(out.sheets.len(), 1);
        assert_eq!(out.sheets[0].placements[0].rotation, 90);
        assert_eq!(out.sheets[0].placements[0].scale, 2.0);
    }

    #[test]
    fn poster_cut_marks_and_labels_are_actual_marks_with_reserved_space() {
        let s = PrintSettings {
            mode: PrintMode::Poster,
            cut_marks: true,
            labels: true,
            border: true,
            ..Default::default()
        };
        let out = plan(&pages(1, 500.0, 300.0), paper(200.0, 200.0), &s).unwrap();
        assert_eq!(out.sheets[0].marks.len(), 13);
        assert_eq!(out.sheets[0].placements[0].clip.y, 12.0);
        assert!(
            matches!(&out.sheets[0].marks[12], Mark::Label { text, .. } if text.starts_with("1:"))
        );
    }

    #[test]
    fn zero_negative_nonfinite_page_and_paper_sizes_fail() {
        for invalid in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::MAX] {
            assert!(
                plan(
                    &pages(1, invalid, 100.0),
                    paper(200.0, 300.0),
                    &Default::default()
                )
                .is_err()
            );
            assert!(
                plan(
                    &pages(1, 100.0, 100.0),
                    paper(invalid, 300.0),
                    &Default::default()
                )
                .is_err()
            );
        }
    }

    #[test]
    fn invalid_settings_and_impossible_areas_fail() {
        let input = pages(1, 100.0, 200.0);
        let cases = [
            PrintSettings {
                dpi: 1200,
                ..Default::default()
            },
            PrintSettings {
                nup: 3,
                ..Default::default()
            },
            PrintSettings {
                scaling: Scaling::Percent(f32::NAN),
                ..Default::default()
            },
            PrintSettings {
                poster_percent: 0.0,
                ..Default::default()
            },
            PrintSettings {
                margin_pt: 200.0,
                ..Default::default()
            },
            PrintSettings {
                gutter_pt: -1.0,
                ..Default::default()
            },
            PrintSettings {
                mode: PrintMode::Nup,
                gutter_pt: 400.0,
                ..Default::default()
            },
            PrintSettings {
                mode: PrintMode::Poster,
                overlap_pt: 200.0,
                ..Default::default()
            },
        ];
        for s in cases {
            assert!(plan(&input, paper(200.0, 300.0), &s).is_err(), "{s:?}");
        }
        let mut bad_paper = paper(200.0, 300.0);
        bad_paper.printable.x = 10.0;
        assert!(plan(&input, bad_paper, &Default::default()).is_err());
        assert!(plan(&[], paper(200.0, 300.0), &Default::default()).is_err());
    }

    #[test]
    fn extreme_posters_and_many_sheets_are_rejected_before_output_allocation() {
        let s = PrintSettings {
            mode: PrintMode::Poster,
            poster_percent: 10_000.0,
            ..Default::default()
        };
        assert!(plan(&pages(1, MAX_PAGE_PT, MAX_PAGE_PT), paper(10.0, 10.0), &s).is_err());
        let s = PrintSettings {
            mode: PrintMode::Poster,
            overlap_pt: 99.999,
            ..Default::default()
        };
        assert!(plan(&pages(1, 1000.0, 1000.0), paper(100.0, 100.0), &s).is_err());
        assert!(
            plan(
                &pages(MAX_SHEETS as u32 + 1, 10.0, 10.0),
                paper(100.0, 100.0),
                &Default::default()
            )
            .is_err()
        );
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later

//! Bounded, device-independent BGRA composition. Preview and printing use the
//! same function; bands are simply windows into the same absolute paper pixels.
//! The callback must return straight-alpha BGRA and honour source pixel ROIs.

use crate::layout::{
    MAX_PAGE_PT, MAX_SHEETS, Mark, Placement, PrintPlan, PrintSettings, Rect, validate_paper,
    validate_settings,
};

/// At most 128 MiB for an output or callback buffer (normally much less for a
/// 512-line printer band). A whole preview is subject to the same budget.
pub const MAX_BUFFER_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_PIXEL_DIMENSION: u32 = 131_072;
const MAX_MARK_WORK: u64 = 128 * 1024 * 1024;
const MAX_COORD_PT: f32 = 100_000_000.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

fn pixel_scale(dpi: f32) -> Result<f64, String> {
    if !dpi.is_finite() || dpi <= 0.0 || dpi > 600.0 {
        return Err("raster dpi must be finite, positive and at most 600".into());
    }
    Ok(dpi as f64 / 72.0)
}

/// Full physical-paper pixel size, including unprintable margins. Dimensions
/// are rounded up once, independently of the requested band or its contents.
pub fn sheet_pixels(plan: &PrintPlan, dpi: f32) -> Result<(u32, u32), String> {
    validate_paper(plan.paper)?;
    let k = pixel_scale(dpi)?;
    let width = (plan.paper.width_pt as f64 * k).ceil();
    let height = (plan.paper.height_pt as f64 * k).ceil();
    if width < 1.0
        || height < 1.0
        || width > MAX_PIXEL_DIMENSION as f64
        || height > MAX_PIXEL_DIMENSION as f64
    {
        return Err("paper exceeds the raster dimension budget".into());
    }
    Ok((width as u32, height as u32))
}

fn buffer_len(width: u32, height: u32) -> Result<usize, String> {
    let bytes = (width as u64)
        .checked_mul(height as u64)
        .and_then(|n| n.checked_mul(4))
        .ok_or("raster byte count overflow")?;
    if width == 0 || height == 0 || bytes > MAX_BUFFER_BYTES as u64 {
        return Err("raster buffer exceeds its 128 MiB budget or is empty".into());
    }
    Ok(bytes as usize)
}

fn finite_coord(value: f32) -> bool {
    value.is_finite() && value.abs() <= MAX_COORD_PT
}

fn validate_rect(rect: Rect) -> bool {
    finite_coord(rect.x)
        && finite_coord(rect.y)
        && rect.w.is_finite()
        && rect.h.is_finite()
        && rect.w > 0.0
        && rect.h > 0.0
        && rect.w <= MAX_COORD_PT
        && rect.h <= MAX_COORD_PT
        && finite_coord(rect.right())
        && finite_coord(rect.bottom())
}

fn validate_placement(p: &Placement, plan: &PrintPlan) -> Result<(), String> {
    let size = p.page_size;
    if !size.w.is_finite()
        || !size.h.is_finite()
        || !(0.001..=MAX_PAGE_PT).contains(&size.w)
        || !(0.001..=MAX_PAGE_PT).contains(&size.h)
        || !matches!(p.rotation, 0 | 90)
        || !p.scale.is_finite()
        || p.scale <= 0.0
        || !validate_rect(p.rect)
        || !validate_rect(p.clip)
    {
        return Err("invalid print placement geometry".into());
    }
    if p.clip.x < 0.0
        || p.clip.y < 0.0
        || p.clip.right() > plan.paper.width_pt + 0.002
        || p.clip.bottom() > plan.paper.height_pt + 0.002
    {
        return Err("placement clip lies outside the paper".into());
    }
    let (w, h) = if p.rotation == 90 {
        (size.h, size.w)
    } else {
        (size.w, size.h)
    };
    for (actual, expected) in [(p.rect.w, w * p.scale), (p.rect.h, h * p.scale)] {
        if !expected.is_finite() || (actual - expected).abs() > 0.002_f32.max(expected.abs() * 1e-5)
        {
            return Err("placement size does not match source page and scale".into());
        }
    }
    Ok(())
}

/// Half-open pixel rectangle using pixel centres. All clipping uses absolute
/// paper coordinates, so changing band boundaries cannot change an edge.
fn clip_pixels(rect: Rect, k: f64) -> (i64, i64, i64, i64) {
    (
        (rect.x as f64 * k - 0.5).ceil() as i64,
        (rect.y as f64 * k - 0.5).ceil() as i64,
        (rect.right() as f64 * k - 0.5).ceil() as i64,
        (rect.bottom() as f64 * k - 0.5).ceil() as i64,
    )
}

/// Source dimensions intentionally multiply in f32, just as the renderer's
/// f32 transformation matrix does. Casting to f64 *before* multiplication can
/// add a spurious boundary pixel (for example 10 pt at scale 0.3).
fn source_dimension(points: f32, scale: f32) -> Result<u32, String> {
    let value = (points * scale).ceil();
    if !value.is_finite() || value < 1.0 || value as f64 > u32::MAX as f64 {
        return Err("rendered source page exceeds the pixel-coordinate budget".into());
    }
    Ok(value as u32)
}

/// Compose a band of opaque white paper. `band_y` is an absolute row in the
/// full sheet, and the returned height is clipped at the paper's bottom edge.
/// Zero-height or out-of-paper bands are errors. No source image is stretched:
/// callback width, height and BGRA byte length must match the requested ROI.
///
/// `render(page, pixels_per_source_point, clockwise_degrees, source_roi)` must
/// give identical pixels for identical absolute source pixel coordinates,
/// whether requested as a full page or as separate tiles. The source ROI is
/// always inside `ceil(rotated_page_size * render_scale)` and nonempty.
pub fn render_band(
    plan: &PrintPlan,
    sheet: usize,
    settings: &PrintSettings,
    dpi: f32,
    band_y: u32,
    band_height: u32,
    mut render: impl FnMut(u32, f32, u16, PixelRect) -> Result<(Vec<u8>, u32, u32), String>,
) -> Result<(Vec<u8>, u32, u32), String> {
    validate_settings(settings)?;
    let (width, full_height) = sheet_pixels(plan, dpi)?;
    if plan.sheets.len() > MAX_SHEETS {
        return Err("print plan exceeds the sheet budget".into());
    }
    let selected = plan
        .sheets
        .get(sheet)
        .ok_or("print sheet index is out of range")?;
    if selected.placements.len() > 16 || selected.marks.len() > 256 {
        return Err("sheet exceeds its placement or mark budget".into());
    }
    if band_height == 0 || band_y >= full_height {
        return Err("raster band is empty or outside the paper".into());
    }
    let height = band_height.min(full_height - band_y);
    let len = buffer_len(width, height)?;
    let k = pixel_scale(dpi)?;
    // Validate all geometry before allocating or invoking an external renderer.
    for p in &selected.placements {
        validate_placement(p, plan)?;
    }
    for mark in &selected.marks {
        validate_mark(mark)?;
    }
    let mut output = Vec::new();
    output
        .try_reserve_exact(len)
        .map_err(|_| "not enough memory for raster band")?;
    output.resize(len, 255);
    for placement in &selected.placements {
        let source_scale = (placement.scale as f64 * k) as f32;
        if !source_scale.is_finite() || source_scale <= 0.0 {
            return Err("invalid source raster scale".into());
        }
        let (source_w, source_h) = if placement.rotation == 90 {
            (placement.page_size.h, placement.page_size.w)
        } else {
            (placement.page_size.w, placement.page_size.h)
        };
        let full_w = source_dimension(source_w, source_scale)?;
        let full_h = source_dimension(source_h, source_scale)?;
        let origin_x = (placement.rect.x as f64 * k).round() as i64;
        let origin_y = (placement.rect.y as f64 * k).round() as i64;
        let (cx0, cy0, cx1, cy1) = clip_pixels(placement.clip, k);
        let x0 = origin_x.max(cx0).max(0);
        let y0 = origin_y.max(cy0).max(band_y as i64);
        let x1 = (origin_x + full_w as i64).min(cx1).min(width as i64);
        let y1 = (origin_y + full_h as i64)
            .min(cy1)
            .min((band_y + height) as i64);
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let roi = PixelRect {
            x: (x0 - origin_x) as u32,
            y: (y0 - origin_y) as u32,
            w: (x1 - x0) as u32,
            h: (y1 - y0) as u32,
        };
        let expected = buffer_len(roi.w, roi.h)?;
        let (pixels, actual_w, actual_h) =
            render(placement.page, source_scale, placement.rotation, roi)?;
        if actual_w != roi.w || actual_h != roi.h || pixels.len() != expected {
            return Err(format!(
                "page {} renderer returned {}x{} / {} bytes for {}x{} / {} bytes",
                placement.page as u64 + 1,
                actual_w,
                actual_h,
                pixels.len(),
                roi.w,
                roi.h,
                expected,
            ));
        }
        for row in 0..roi.h as usize {
            let source_row = row * roi.w as usize * 4;
            let dest_row =
                (((y0 as u32 - band_y) as usize + row) * width as usize + x0 as usize) * 4;
            for col in 0..roi.w as usize {
                let src = source_row + col * 4;
                let dst = dest_row + col * 4;
                let alpha = pixels[src + 3] as u32;
                for channel in 0..3 {
                    output[dst + channel] = ((pixels[src + channel] as u32 * alpha
                        + output[dst + channel] as u32 * (255 - alpha)
                        + 127)
                        / 255) as u8;
                }
                // White paper is opaque, even if every source is transparent.
                output[dst + 3] = 255;
            }
        }
    }
    let mut work = 0u64;
    let band = PixelRect {
        x: 0,
        y: band_y,
        w: width,
        h: height,
    };
    for mark in &selected.marks {
        draw_mark(&mut output, band, plan.paper.printable, k, mark, &mut work)?;
    }
    if settings.grayscale {
        for pixel in output.chunks_exact_mut(4) {
            let gray = ((29 * pixel[0] as u32 + 150 * pixel[1] as u32 + 77 * pixel[2] as u32 + 128)
                >> 8) as u8;
            pixel[0] = gray;
            pixel[1] = gray;
            pixel[2] = gray;
        }
    }
    Ok((output, width, height))
}

/// Original 3×5 print-mark lettering shared by raster and vector output.
pub fn glyph(byte: u8) -> Option<[u8; 5]> {
    Some(match byte {
        b'0' => [7, 5, 5, 5, 7],
        b'1' => [2, 6, 2, 2, 7],
        b'2' => [7, 1, 7, 4, 7],
        b'3' => [7, 1, 7, 1, 7],
        b'4' => [5, 5, 7, 1, 1],
        b'5' => [7, 4, 7, 1, 7],
        b'6' => [7, 4, 7, 5, 7],
        b'7' => [7, 1, 2, 2, 2],
        b'8' => [7, 5, 7, 5, 7],
        b'9' => [7, 5, 7, 1, 7],
        b':' => [0, 2, 0, 2, 0],
        b'/' => [1, 1, 2, 4, 4],
        b',' => [0, 0, 0, 2, 4],
        b'-' => [0, 0, 7, 0, 0],
        b'.' => [0, 0, 0, 0, 2],
        b' ' => [0; 5],
        _ => return None,
    })
}

fn validate_mark(mark: &Mark) -> Result<(), String> {
    match mark {
        Mark::Line { from, to, width_pt } => {
            if ![from.0, from.1, to.0, to.1].into_iter().all(finite_coord)
                || !width_pt.is_finite()
                || *width_pt <= 0.0
                || *width_pt > 14_400.0
            {
                return Err("invalid print mark geometry".into());
            }
        }
        Mark::Label {
            at,
            text,
            height_pt,
        } => {
            if !finite_coord(at.0)
                || !finite_coord(at.1)
                || !height_pt.is_finite()
                || *height_pt <= 0.0
                || *height_pt > 14_400.0
                || text.is_empty()
                || text.len() > 128
                || !text.bytes().all(|b| glyph(b).is_some())
            {
                return Err("invalid print label geometry or unsupported lettering".into());
            }
        }
    }
    Ok(())
}

fn draw_mark(
    output: &mut [u8],
    band: PixelRect,
    printable: Rect,
    k: f64,
    mark: &Mark,
    work: &mut u64,
) -> Result<(), String> {
    let width = band.w;
    let height = band.h;
    let band_y = band.y;
    let (left, top, right, bottom) = match mark {
        Mark::Line { from, to, width_pt } => {
            let radius = (*width_pt as f64 * k).max(1.0) * 0.5;
            let (ax, ay) = (
                (from.0 as f64 * k).round() + 0.5,
                (from.1 as f64 * k).round() + 0.5,
            );
            let (bx, by) = (
                (to.0 as f64 * k).round() + 0.5,
                (to.1 as f64 * k).round() + 0.5,
            );
            (
                ax.min(bx) - radius,
                ay.min(by) - radius,
                ax.max(bx) + radius,
                ay.max(by) + radius,
            )
        }
        Mark::Label {
            at,
            text,
            height_pt,
        } => {
            let unit = *height_pt as f64 * k / 5.0;
            (
                at.0 as f64 * k,
                at.1 as f64 * k,
                at.0 as f64 * k + text.len() as f64 * 4.0 * unit,
                at.1 as f64 * k + 5.0 * unit,
            )
        }
    };
    // Marks never enter the printer's unprintable border: integer, pixel-centre
    // bounds from the printable rectangle, then this band's rows.
    let (px0, py0, px1, py1) = clip_pixels(printable, k);
    let x0 = (left.floor() as i64).max(px0).max(0).min(width as i64) as u32;
    let x1 = (right.ceil() as i64)
        .min(px1)
        .min(width as i64)
        .max(x0 as i64) as u32;
    let y0 = (top.floor() as i64)
        .max(py0)
        .max(band_y as i64)
        .min((band_y + height) as i64) as u32;
    let y1 = (bottom.ceil() as i64)
        .min(py1)
        .min((band_y + height) as i64)
        .max(y0 as i64) as u32;
    let visits = x1.saturating_sub(x0) as u64 * y1.saturating_sub(y0) as u64;
    *work = work.checked_add(visits).ok_or("print mark work overflow")?;
    if *work > MAX_MARK_WORK {
        return Err("print marks exceed the raster work budget".into());
    }
    match mark {
        Mark::Line { from, to, width_pt } => {
            let ax = (from.0 as f64 * k).round() + 0.5;
            let ay = (from.1 as f64 * k).round() + 0.5;
            let bx = (to.0 as f64 * k).round() + 0.5;
            let by = (to.1 as f64 * k).round() + 0.5;
            let dx = bx - ax;
            let dy = by - ay;
            let length2 = dx * dx + dy * dy;
            let radius2 = ((*width_pt as f64 * k).max(1.0) * 0.5).powi(2);
            for y in y0..y1 {
                for x in x0..x1 {
                    let px = x as f64 + 0.5;
                    let py = y as f64 + 0.5;
                    let t = if length2 == 0.0 {
                        0.0
                    } else {
                        ((px - ax) * dx + (py - ay) * dy) / length2
                    }
                    .clamp(0.0, 1.0);
                    let distance2 = (px - ax - t * dx).powi(2) + (py - ay - t * dy).powi(2);
                    if distance2 <= radius2 {
                        black(output, width, band_y, x, y);
                    }
                }
            }
        }
        Mark::Label {
            at,
            text,
            height_pt,
        } => {
            let unit = *height_pt as f64 * k / 5.0;
            let left = at.0 as f64 * k;
            let top = at.1 as f64 * k;
            for y in y0..y1 {
                let gy = ((y as f64 + 0.5 - top) / unit).floor() as i64;
                if !(0..5).contains(&gy) {
                    continue;
                }
                for x in x0..x1 {
                    let gx = ((x as f64 + 0.5 - left) / unit).floor() as i64;
                    if gx < 0 || gx as usize / 4 >= text.len() || gx % 4 == 3 {
                        continue;
                    }
                    let byte = text.as_bytes()[gx as usize / 4];
                    if let Some(bits) = glyph(byte) {
                        if bits[gy as usize] & (1 << (2 - gx % 4)) != 0 {
                            black(output, width, band_y, x, y);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn black(output: &mut [u8], width: u32, band_y: u32, x: u32, y: u32) {
    let offset = (((y - band_y) as usize * width as usize) + x as usize) * 4;
    output[offset..offset + 4].copy_from_slice(&[0, 0, 0, 255]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PageSize;
    use crate::layout::{self, Binding, BookletSide, PaperGeometry, PrintMode, Scaling};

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

    fn pattern(
        page: u32,
        _: f32,
        rotation: u16,
        roi: PixelRect,
    ) -> Result<(Vec<u8>, u32, u32), String> {
        let mut pixels = Vec::new();
        for y in roi.y..roi.y + roi.h {
            for x in roi.x..roi.x + roi.w {
                pixels.extend_from_slice(&[
                    (x % 251) as u8,
                    (y % 239) as u8,
                    ((page + rotation as u32) % 255) as u8,
                    ((x + y) % 256) as u8,
                ]);
            }
        }
        Ok((pixels, roi.w, roi.h))
    }

    fn compare_bands(plan: &PrintPlan, settings: &PrintSettings, dpi: f32, band: u32) {
        let (_, h) = sheet_pixels(plan, dpi).unwrap();
        for index in 0..plan.sheets.len() {
            let (whole, width, height) =
                render_band(plan, index, settings, dpi, 0, h, pattern).unwrap();
            let mut stitched = Vec::new();
            let mut y = 0;
            while y < h {
                let (bytes, w, rows) =
                    render_band(plan, index, settings, dpi, y, band, pattern).unwrap();
                assert_eq!(w, width);
                stitched.extend(bytes);
                y += rows;
            }
            assert_eq!(height, h);
            assert_eq!(whole, stitched, "sheet {index}, dpi {dpi}, band {band}");
        }
    }

    #[test]
    fn whole_and_bands_identical_for_all_modes_and_grayscale() {
        let pages = [
            (3, PageSize { w: 63.25, h: 92.75 }),
            (
                8,
                PageSize {
                    w: 120.5,
                    h: 51.125,
                },
            ),
            (2, PageSize { w: 72.0, h: 100.0 }),
        ];
        for mode in [
            PrintMode::Size,
            PrintMode::Nup,
            PrintMode::Booklet,
            PrintMode::Poster,
        ] {
            for grayscale in [false, true] {
                let settings = PrintSettings {
                    mode,
                    grayscale,
                    nup: 4,
                    border: true,
                    cut_marks: true,
                    labels: true,
                    overlap_pt: 7.25,
                    margin_pt: 1.125,
                    gutter_pt: 2.125,
                    poster_percent: 130.0,
                    ..Default::default()
                };
                let plan = layout::plan(&pages, paper(90.125, 110.25), &settings).unwrap();
                compare_bands(&plan, &settings, 73.5, 17);
            }
        }
    }

    #[test]
    fn printer_512_line_bands_match_whole_at_150_300_600_dpi() {
        let settings = PrintSettings {
            border: true,
            ..Default::default()
        };
        let plan = layout::plan(
            &[(0, PageSize { w: 70.3, h: 80.7 })],
            paper(75.5, 95.125),
            &settings,
        )
        .unwrap();
        for dpi in [150.0, 300.0, 600.0] {
            compare_bands(&plan, &settings, dpi, 512);
        }
    }

    #[test]
    fn callback_roi_is_inside_rotated_scaled_source_even_at_fractional_edges() {
        let settings = PrintSettings {
            scaling: Scaling::Percent(30.0),
            ..Default::default()
        };
        let plan = layout::plan(
            &[(5, PageSize { w: 100.0, h: 200.0 })],
            paper(67.3, 41.9),
            &settings,
        )
        .unwrap();
        let mut calls = 0;
        render_band(
            &plan,
            0,
            &settings,
            72.0,
            0,
            100,
            |page, scale, rotation, roi| {
                assert_eq!(page, 5);
                let (w, h) = if rotation == 90 {
                    (200.0, 100.0)
                } else {
                    (100.0, 200.0)
                };
                assert!(roi.x as u64 + roi.w as u64 <= (w * scale).ceil() as u64);
                assert!(roi.y as u64 + roi.h as u64 <= (h * scale).ceil() as u64);
                calls += 1;
                Ok((vec![255; roi.w as usize * roi.h as usize * 4], roi.w, roi.h))
            },
        )
        .unwrap();
        assert_eq!(calls, 1);
        assert_eq!(source_dimension(10.0, 0.3).unwrap(), 3);
    }

    #[test]
    fn actual_size_negative_origin_crops_source_without_stretching() {
        let settings = PrintSettings {
            scaling: Scaling::Actual,
            auto_rotate: false,
            ..Default::default()
        };
        let plan = layout::plan(
            &[(0, PageSize { w: 30.0, h: 40.0 })],
            paper(10.0, 20.0),
            &settings,
        )
        .unwrap();
        let mut request = None;
        render_band(&plan, 0, &settings, 72.0, 0, 20, |_, _, _, roi| {
            request = Some(roi);
            Ok((vec![255; roi.w as usize * roi.h as usize * 4], roi.w, roi.h))
        })
        .unwrap();
        assert_eq!(
            request,
            Some(PixelRect {
                x: 10,
                y: 10,
                w: 10,
                h: 20
            })
        );
    }

    #[test]
    fn opaque_white_paper_composites_straight_alpha() {
        let settings = PrintSettings::default();
        let plan = layout::plan(
            &[(0, PageSize { w: 3.0, h: 1.0 })],
            paper(3.0, 1.0),
            &settings,
        )
        .unwrap();
        let (out, _, _) = render_band(&plan, 0, &settings, 72.0, 0, 1, |_, _, _, roi| {
            Ok((
                vec![10, 20, 30, 0, 10, 20, 30, 255, 10, 20, 30, 128],
                roi.w,
                roi.h,
            ))
        })
        .unwrap();
        assert_eq!(&out[..4], &[255, 255, 255, 255]);
        assert_eq!(&out[4..8], &[10, 20, 30, 255]);
        assert_eq!(&out[8..], &[132, 137, 142, 255]);
    }

    #[test]
    fn grayscale_uses_integer_rgb_weights_after_alpha_blending() {
        let settings = PrintSettings {
            grayscale: true,
            ..Default::default()
        };
        let plan = layout::plan(
            &[(0, PageSize { w: 1.0, h: 1.0 })],
            paper(1.0, 1.0),
            &settings,
        )
        .unwrap();
        let (out, _, _) = render_band(&plan, 0, &settings, 72.0, 0, 1, |_, _, _, _| {
            Ok((vec![0, 0, 255, 255], 1, 1))
        })
        .unwrap();
        assert_eq!(out, [77, 77, 77, 255]);
    }

    #[test]
    fn mismatched_callback_dimensions_and_byte_count_are_errors() {
        let settings = PrintSettings::default();
        let plan = layout::plan(
            &[(0, PageSize { w: 10.0, h: 10.0 })],
            paper(10.0, 10.0),
            &settings,
        )
        .unwrap();
        assert!(
            render_band(&plan, 0, &settings, 72.0, 0, 10, |_, _, _, roi| Ok((
                vec![0; 400],
                roi.w - 1,
                roi.h
            )))
            .is_err()
        );
        assert!(
            render_band(&plan, 0, &settings, 72.0, 0, 10, |_, _, _, roi| Ok((
                vec![0; 399],
                roi.w,
                roi.h
            )))
            .is_err()
        );
        assert!(
            render_band(&plan, 0, &settings, 72.0, 0, 10, |_, _, _, _| Err(
                "render failed".into()
            ))
            .is_err()
        );
    }

    #[test]
    fn physical_unprintable_margins_stay_white() {
        let settings = PrintSettings::default();
        let p = PaperGeometry {
            width_pt: 10.0,
            height_pt: 10.0,
            printable: Rect {
                x: 2.0,
                y: 3.0,
                w: 6.0,
                h: 5.0,
            },
        };
        let plan = layout::plan(&[(0, PageSize { w: 6.0, h: 5.0 })], p, &settings).unwrap();
        let (out, width, _) = render_band(&plan, 0, &settings, 72.0, 0, 10, |_, _, _, roi| {
            Ok((
                vec![0; roi.w as usize * roi.h as usize * 4]
                    .chunks_exact(4)
                    .flat_map(|_| [0, 0, 0, 255])
                    .collect(),
                roi.w,
                roi.h,
            ))
        })
        .unwrap();
        let pixel = |x: usize, y: usize| {
            &out[(y * width as usize + x) * 4..(y * width as usize + x) * 4 + 4]
        };
        assert_eq!(pixel(0, 0), [255; 4]);
        assert_eq!(pixel(2, 3), [0, 0, 0, 255]);
        assert_eq!(pixel(8, 7), [255; 4]);
    }

    #[test]
    fn last_band_clips_to_paper_and_blank_booklet_back_skips_renderer() {
        let settings = PrintSettings {
            mode: PrintMode::Booklet,
            binding: Binding::Right,
            booklet_side: BookletSide::Both,
            ..Default::default()
        };
        let plan = layout::plan(
            &[(0, PageSize { w: 10.0, h: 10.0 })],
            paper(20.0, 10.0),
            &settings,
        )
        .unwrap();
        let (out, w, h) = render_band(&plan, 1, &settings, 72.0, 8, u32::MAX, |_, _, _, _| {
            panic!("blank face must not render")
        })
        .unwrap();
        assert_eq!((w, h), (20, 2));
        assert!(out.iter().all(|&b| b == 255));
    }

    #[test]
    fn labels_borders_and_cut_marks_change_real_pixels() {
        let settings = PrintSettings {
            mode: PrintMode::Poster,
            labels: true,
            cut_marks: true,
            border: true,
            ..Default::default()
        };
        let plan = layout::plan(
            &[(0, PageSize { w: 40.0, h: 40.0 })],
            paper(30.0, 40.0),
            &settings,
        )
        .unwrap();
        let (out, width, _) = render_band(&plan, 0, &settings, 72.0, 0, 40, |_, _, _, roi| {
            Ok((vec![255; roi.w as usize * roi.h as usize * 4], roi.w, roi.h))
        })
        .unwrap();
        assert!(
            out[..width as usize * 11 * 4]
                .chunks_exact(4)
                .any(|p| p == [0, 0, 0, 255])
        );
        assert!(
            out[width as usize * 12 * 4..]
                .chunks_exact(4)
                .any(|p| p == [0, 0, 0, 255])
        );
    }

    #[test]
    fn invalid_band_sheet_dpi_and_huge_allocation_fail_before_callback() {
        let settings = PrintSettings::default();
        let plan = layout::plan(
            &[(0, PageSize { w: 10.0, h: 10.0 })],
            paper(10.0, 10.0),
            &settings,
        )
        .unwrap();
        for (sheet, dpi, y, h) in [
            (1, 72.0, 0, 1),
            (0, f32::NAN, 0, 1),
            (0, 601.0, 0, 1),
            (0, 0.0, 0, 1),
            (0, 72.0, 10, 1),
            (0, 72.0, 0, 0),
        ] {
            assert!(
                render_band(&plan, sheet, &settings, dpi, y, h, |_, _, _, _| panic!(
                    "invalid input must not render"
                ))
                .is_err()
            );
        }
        let huge = layout::plan(
            &[(
                0,
                PageSize {
                    w: 1000.0,
                    h: 1000.0,
                },
            )],
            paper(14_400.0, 14_400.0),
            &settings,
        )
        .unwrap();
        assert!(
            render_band(
                &huge,
                0,
                &settings,
                600.0,
                0,
                u32::MAX,
                |_, _, _, _| panic!("oversized allocation must not render")
            )
            .is_err()
        );
    }

    #[test]
    fn public_plan_tampering_is_validated() {
        let settings = PrintSettings::default();
        let mut plan = layout::plan(
            &[(0, PageSize { w: 10.0, h: 10.0 })],
            paper(10.0, 10.0),
            &settings,
        )
        .unwrap();
        plan.sheets[0].placements[0].scale = f32::NAN;
        assert!(
            render_band(&plan, 0, &settings, 72.0, 0, 10, |_, _, _, _| panic!(
                "invalid placement"
            ))
            .is_err()
        );
        plan.sheets[0].placements[0].scale = 1.0;
        plan.sheets[0].marks.push(Mark::Label {
            at: (0.0, 0.0),
            text: "unsupported".into(),
            height_pt: 8.0,
        });
        assert!(
            render_band(&plan, 0, &settings, 72.0, 0, 10, |_, _, _, _| panic!(
                "invalid mark"
            ))
            .is_err()
        );
    }
}

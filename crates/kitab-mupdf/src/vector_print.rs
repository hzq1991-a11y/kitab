// SPDX-License-Identifier: AGPL-3.0-or-later

//! Vector sheet output. The layout plan is the sole source of placement geometry.

struct SafeWriter {
    writer: std::mem::ManuallyDrop<DocumentWriter>,
    context: *mut mupdf_sys::fz_context,
    raw: Option<usize>,
}

impl SafeWriter {
    fn new(path: &str) -> Result<Self, String> {
        let context = crate::ffi::context_ptr().ok_or("MuPDF context pointer unavailable")?;
        // Wrap immediately: no path below may invoke upstream's unsafe close-on-drop.
        let writer =
            std::mem::ManuallyDrop::new(DocumentWriter::new(path, "pdf", "compress").map_err(err)?);
        // If an upstream upgrade changes Debug, fail closed. ManuallyDrop then
        // deliberately leaks only this newly-created empty writer rather than
        // invoking an unchecked C close. The ffi unit test pins this contract.
        let raw = crate::ffi::writer_addr(&writer)
            .ok_or("MuPDF writer Debug format changed; vector export disabled")?;
        Ok(Self {
            writer,
            context,
            raw: Some(raw),
        })
    }

    fn finish(mut self) -> Result<(), String> {
        let raw = self.raw.take().ok_or("writer already released")?;
        crate::ffi::finish_writer(self.context, raw)
    }
}

impl std::ops::Deref for SafeWriter {
    type Target = DocumentWriter;
    fn deref(&self) -> &Self::Target {
        &self.writer
    }
}

impl std::ops::DerefMut for SafeWriter {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.writer
    }
}

impl Drop for SafeWriter {
    fn drop(&mut self) {
        if let Some(raw) = self.raw.take() {
            crate::ffi::abort_writer(self.context, raw);
        }
    }
}

use std::path::Path;
use std::sync::Arc;

use kitab_print::layout::{MAX_PLACEMENTS, MAX_SHEETS, Mark, Placement, PrintPlan, Rect};
use mupdf::{ColorParams, Colorspace, Device, DocumentWriter, Matrix};

use crate::doc::OpenDoc;

type Wanted = Arc<dyn Fn() -> bool + Send + Sync>;

fn err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn path_rect(r: Rect) -> Result<mupdf::Path, String> {
    let mut p = mupdf::Path::new().map_err(err)?;
    p.rect(r.x, r.y, r.right(), r.bottom()).map_err(err)?;
    Ok(p)
}

fn valid_rect(r: Rect) -> bool {
    [r.x, r.y, r.w, r.h, r.right(), r.bottom()]
        .into_iter()
        .all(|v| v.is_finite() && v.abs() <= 100_000_000.0)
        && r.w > 0.0
        && r.h > 0.0
}

fn validate(plan: &PrintPlan, pages: u32) -> Result<(), String> {
    // Reuse the public paper validator without allocating a raster buffer.
    kitab_print::raster::sheet_pixels(plan, 72.0)?;
    if plan.sheets.is_empty() || plan.sheets.len() > MAX_SHEETS {
        return Err("invalid vector print sheet count".into());
    }
    let mut placements = 0usize;
    let mut marks = 0usize;
    for sheet in &plan.sheets {
        placements = placements
            .checked_add(sheet.placements.len())
            .ok_or("too many placements")?;
        marks = marks
            .checked_add(sheet.marks.len())
            .ok_or("too many marks")?;
        if placements > MAX_PLACEMENTS || marks > 500_000 {
            return Err("vector print plan exceeds its geometry budget".into());
        }
        for p in &sheet.placements {
            if p.page >= pages
                || !matches!(p.rotation, 0 | 90)
                || !p.scale.is_finite()
                || p.scale <= 0.0
                || !valid_rect(p.rect)
                || !valid_rect(p.clip)
                || ![p.page_size.w, p.page_size.h]
                    .into_iter()
                    .all(|v| v.is_finite() && (0.001..=1_000_000.0).contains(&v))
            {
                return Err("invalid vector print placement".into());
            }
            let (w, h) = if p.rotation == 90 {
                (p.page_size.h, p.page_size.w)
            } else {
                (p.page_size.w, p.page_size.h)
            };
            if (p.rect.w - w * p.scale).abs() > 0.01 || (p.rect.h - h * p.scale).abs() > 0.01 {
                return Err("print placement dimensions disagree with its scale".into());
            }
        }
        for mark in &sheet.marks {
            match mark {
                Mark::Line { from, to, width_pt } => {
                    if ![from.0, from.1, to.0, to.1]
                        .into_iter()
                        .all(|v| v.is_finite() && v.abs() <= 100_000_000.0)
                        || !width_pt.is_finite()
                        || !(0.001..=14_400.0).contains(width_pt)
                    {
                        return Err("invalid vector print line".into());
                    }
                }
                Mark::Label {
                    at,
                    text,
                    height_pt,
                } => {
                    if ![at.0, at.1]
                        .into_iter()
                        .all(|v| v.is_finite() && v.abs() <= 100_000_000.0)
                        || !height_pt.is_finite()
                        || !(0.001..=14_400.0).contains(height_pt)
                        || text.is_empty()
                        || text.len() > 128
                        || !text.bytes().all(|b| glyph(b).is_some())
                    {
                        return Err("invalid vector print label".into());
                    }
                }
            }
        }
    }
    Ok(())
}

/// MuPDF page coordinates already account for its CropBox and intrinsic Rotate.
/// Normalise its bounds, then apply the planner's clockwise turn in top-left space.
fn matrix(p: &Placement, b: mupdf::Rect) -> Matrix {
    let s = p.scale;
    if p.rotation == 90 {
        Matrix::new(0.0, s, -s, 0.0, p.rect.x + s * b.y1, p.rect.y - s * b.x0)
    } else {
        Matrix::new(s, 0.0, 0.0, s, p.rect.x - s * b.x0, p.rect.y - s * b.y0)
    }
}

fn fill(device: &Device, path: &mupdf::Path) -> Result<(), String> {
    device
        .fill_path(
            path,
            false,
            &Matrix::IDENTITY,
            &Colorspace::device_gray(),
            &[0.0],
            1.0,
            ColorParams::default(),
        )
        .map_err(err)
}

use kitab_print::raster::glyph;

fn draw_mark(device: &Device, mark: &Mark) -> Result<(), String> {
    let mut path = mupdf::Path::new().map_err(err)?;
    match mark {
        Mark::Line { from, to, width_pt } => {
            let dx = to.0 - from.0;
            let dy = to.1 - from.1;
            let len = dx.hypot(dy);
            if len == 0.0 {
                return Ok(());
            }
            let x = -dy / len * width_pt * 0.5;
            let y = dx / len * width_pt * 0.5;
            path.move_to(from.0 + x, from.1 + y).map_err(err)?;
            path.line_to(to.0 + x, to.1 + y).map_err(err)?;
            path.line_to(to.0 - x, to.1 - y).map_err(err)?;
            path.line_to(from.0 - x, from.1 - y).map_err(err)?;
            path.close().map_err(err)?;
        }
        Mark::Label {
            at,
            text,
            height_pt,
        } => {
            let u = height_pt / 5.0;
            for (i, b) in text.bytes().enumerate() {
                for (row, bits) in glyph(b)
                    .ok_or("unsupported vector label")?
                    .into_iter()
                    .enumerate()
                {
                    for col in 0..3 {
                        if bits & (1 << (2 - col)) != 0 {
                            let x = at.0 + (i * 4 + col) as f32 * u;
                            let y = at.1 + row as f32 * u;
                            path.rect(x, y, x + u, y + u).map_err(err)?;
                        }
                    }
                }
            }
        }
    }
    fill(device, &path)
}

fn reject_source(source: &Path, out: &Path) -> Result<(), String> {
    let source = source.canonicalize().map_err(err)?;
    if out.exists() && same_file::is_same_file(&source, out).map_err(err)? {
        return Err("choose a different file name than the original".into());
    }
    // Also catches case aliases and symlinks when the destination exists.
    if out.canonicalize().ok().as_ref() == Some(&source) {
        return Err("choose a different file name than the original".into());
    }
    Ok(())
}

pub(crate) fn export(
    doc: &OpenDoc,
    source: &Path,
    plan: &PrintPlan,
    out: &Path,
    wanted: Wanted,
) -> Result<bool, String> {
    if !wanted() {
        return Ok(false);
    }
    validate(plan, doc.page_count)?;
    reject_source(source, out)?;
    if !crate::ffi::permissions(&doc.pdf).is_some_and(|p| p.print) {
        return Err("this document does not allow printing".into());
    }
    let parent = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // A private random sibling avoids clobbering any other job's intermediate file.
    let staging = tempfile::Builder::new()
        .prefix(".kitab-vector-")
        .tempdir_in(parent)
        .map_err(err)?;
    let tmp = staging.path().join("sheets.pdf");
    {
        let mut writer =
            SafeWriter::new(tmp.to_str().ok_or("the file name is not valid Unicode")?)?;
        for sheet in &plan.sheets {
            if !wanted() {
                return Ok(false);
            }
            let device = writer
                .begin_page(mupdf::Rect {
                    x0: 0.0,
                    y0: 0.0,
                    x1: plan.paper.width_pt,
                    y1: plan.paper.height_pt,
                })
                .map_err(err)?;
            // Always return the borrowed device to its writer, even on error or
            // cancellation; dropping it alone would leave an active writer page.
            let drawn = (|| -> Result<bool, String> {
                let printable = path_rect(plan.paper.printable)?;
                device
                    .clip_path(&printable, false, &Matrix::IDENTITY)
                    .map_err(err)?;
                for p in &sheet.placements {
                    if !wanted() {
                        return Ok(false);
                    }
                    let page = doc.pdf.load_page(p.page as i32).map_err(err)?;
                    let bounds = page.bounds().map_err(err)?;
                    // Refuse a stale plan after a document relayout or page box change.
                    if ((bounds.x1 - bounds.x0) - p.page_size.w).abs() > 0.05
                        || ((bounds.y1 - bounds.y0) - p.page_size.h).abs() > 0.05
                    {
                        return Err("document page geometry changed; rebuild the print plan".into());
                    }
                    let clip = path_rect(p.clip)?;
                    device
                        .clip_path(&clip, false, &Matrix::IDENTITY)
                        .map_err(err)?;
                    let cookie = mupdf::Cookie::new().map_err(err)?;
                    let check = wanted.clone();
                    let watch = crate::ffi::cookie_addr(&cookie)
                        .map(|addr| crate::abort::watch_render(addr, Box::new(move || !check())));
                    let result = page.run_with_cookie(&device, &matrix(p, bounds), &cookie);
                    let cancelled = !wanted() || watch.as_ref().is_some_and(|w| w.aborted());
                    drop(watch);
                    if cancelled {
                        return Ok(false);
                    }
                    result.map_err(err)?;
                    device.pop_clip().map_err(err)?;
                }
                for mark in &sheet.marks {
                    if !wanted() {
                        return Ok(false);
                    }
                    draw_mark(&device, mark)?;
                }
                device.pop_clip().map_err(err)?;
                Ok(true)
            })();
            let ended = writer.end_page(device).map_err(err);
            let drawn = drawn?;
            ended?;
            if !drawn {
                return Ok(false);
            }
        }
        if !wanted() {
            return Ok(false);
        }
        writer.finish()?;
    }
    if !wanted() {
        return Ok(false);
    }
    // Validate the completed file before publishing; a failed close cannot expose
    // a partial destination. Keep all original destination bytes until commit.
    let pdf =
        mupdf::pdf::PdfDocument::open(tmp.to_str().ok_or("invalid output path")?).map_err(err)?;
    if pdf.page_count().map_err(err)? as usize != plan.sheets.len() {
        return Err("incomplete vector print PDF".into());
    }
    drop(pdf);
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&tmp)
        .map_err(err)?
        .sync_all()
        .map_err(err)?;
    reject_source(source, out)?;
    if !wanted() {
        return Ok(false);
    }
    std::fs::rename(&tmp, out).map_err(err)?;
    Ok(true)
}

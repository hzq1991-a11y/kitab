// SPDX-License-Identifier: AGPL-3.0-or-later

//! The print sheet (Ctrl+P, PLAN.md §3.8): which pages, how they are laid out
//! on paper (one per sheet, several per sheet, a booklet or a poster), how big,
//! and a preview of the sheet that will come out. The printer and its paper
//! come from the system's dialog; the sheets are drawn by the engine's print
//! path, band by band, and sent through the platform printer.

use super::Workspace;
use super::tools_ui::dialog_button;
use crate::engine::{DocEngine, Wanted};
use crate::i18n::{tr, trf};
use crate::reader::Reader;
use crate::settings_view::{Click, segmented_named as settings_segmented};
use crate::style::Style;
use crate::text_field::{FieldEvent, TextField, new_field};
use gpui::{
    AnyElement, AppContext, ClickEvent, Context, Entity, FontWeight, ImageSource,
    InteractiveElement, IntoElement, MouseButton, ParentElement, RenderImage, SharedString,
    StatefulInteractiveElement, Styled, Subscription, WeakEntity, Window, div,
    prelude::FluentBuilder, px,
};
use kitab_core::{RenderRequest, TilePx, parse_page_ranges};
use kitab_print::PageSize;
use kitab_print::layout::{
    Binding, BookletSide, PageOrder, PaperGeometry, PrintMode, PrintPlan, PrintSettings, Scaling,
};
use kitab_print::raster::{self, PixelRect};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Preview sheets are drawn at this resolution: enough to read the layout,
/// a fraction of the memory of a print sheet.
const PREVIEW_DPI: f32 = 72.0;
const PREVIEW_W: f32 = 200.0;
const PREVIEW_H: f32 = 240.0;

/// A Markdown document laid out for paper while it prints: MuPDF's pages
/// of kitab-md's print HTML (A4), closed and deleted when printing ends.
pub(super) struct MdPrint {
    reader: gpui::EntityId,
    doc: crate::engine::DocHandle,
    sizes: Vec<kitab_core::SizePt>,
    file: std::path::PathBuf,
}

/// What printing draws from: the tab's document, or its paper layout.
struct PrintSrc {
    doc: crate::engine::DocHandle,
    sizes: Vec<kitab_core::SizePt>,
    title: String,
    count: u32,
    /// 0-based.
    current: u32,
}

#[derive(Clone, Copy, PartialEq)]
enum Which {
    All,
    Current,
    Range,
}

/// Odd/even pages of the selection, as numbered in the document (1-based).
#[derive(Clone, Copy, PartialEq)]
enum Subset {
    All,
    Odd,
    Even,
}

/// The raster handed to GPUI stays in BGRA byte order, even though its
/// storage type is called RgbaImage.
struct PreviewImage {
    image: Arc<RenderImage>,
    width: f32,
    height: f32,
}

/// Keep the last completed sheet visible while its replacement is drawn.
/// The generation guard still prevents a superseded result being accepted.
enum Preview {
    Empty,
    Busy(Option<PreviewImage>),
    Ready(PreviewImage),
    Failed(String),
}

impl Preview {
    fn begin(&mut self) {
        let previous = match std::mem::replace(self, Self::Empty) {
            Self::Ready(image) | Self::Busy(Some(image)) => Some(image),
            _ => None,
        };
        *self = Self::Busy(previous);
    }

    fn image(&self) -> Option<&PreviewImage> {
        match self {
            Self::Ready(image) | Self::Busy(Some(image)) => Some(image),
            _ => None,
        }
    }
}

pub(super) struct PrintSheet {
    reader: Entity<Reader>,
    which: Which,
    subset: Subset,
    reverse: bool,
    range: Entity<TextField>,
    percent: Entity<TextField>,
    /// The last accepted custom percentage, so switching to Custom twice
    /// doesn't forget what was typed.
    custom_percent: f32,
    settings: PrintSettings,
    /// The printer's paper, from the system dialog.
    paper: PaperGeometry,
    /// The orientation selected in the system dialog, restored outside Booklet.
    preferred_landscape: bool,
    printer: Option<kitab_print::Printer>,
    printer_loading: bool,
    choosing_printer: bool,
    plan: Option<PrintPlan>,
    plan_error: Option<String>,
    preview: Preview,
    preview_sheet: usize,
    preview_generation: u64,
    preview_cancel: Arc<AtomicBool>,
    busy: bool,
    exporting: bool,
    cancel: Arc<AtomicBool>,
    serial: u64,
    _range: Subscription,
    _percent: Subscription,
}

fn percent_of(text: &str) -> f32 {
    let text = text.trim();
    text.strip_suffix('%')
        .unwrap_or(text)
        .trim()
        .parse::<f32>()
        .unwrap_or(f32::NAN)
}

/// A printer is optional while the panel opens. A4 is a labelled estimate
/// until a real driver's physical paper and imageable rectangle arrive.
fn preview_paper() -> PaperGeometry {
    PaperGeometry {
        width_pt: 595.2756,
        height_pt: 841.8898,
        printable: kitab_print::layout::Rect {
            x: 0.0,
            y: 0.0,
            w: 595.2756,
            h: 841.8898,
        },
    }
}

/// Rotate only an estimated paper rectangle; a real device must report its
/// own margins again after ResetDC rather than assuming symmetric margins.
fn orient_paper(paper: PaperGeometry, landscape: bool) -> PaperGeometry {
    if (paper.width_pt > paper.height_pt) == landscape || paper.width_pt == paper.height_pt {
        return paper;
    }
    let p = paper.printable;
    PaperGeometry {
        width_pt: paper.height_pt,
        height_pt: paper.width_pt,
        printable: if landscape {
            kitab_print::layout::Rect {
                x: paper.height_pt - p.bottom(),
                y: p.x,
                w: p.h,
                h: p.w,
            }
        } else {
            kitab_print::layout::Rect {
                x: p.y,
                y: paper.width_pt - p.right(),
                w: p.h,
                h: p.w,
            }
        },
    }
}

fn segmented_named(
    prefix: &'static str,
    choices: Vec<(SharedString, bool, Click)>,
    st: &Style,
) -> AnyElement {
    settings_segmented(
        prefix,
        choices
            .into_iter()
            .map(|(label, on, click)| (crate::i18n::tr_any(&label).to_owned().into(), on, click))
            .collect(),
        st,
    )
}

#[cfg(test)]
mod print_input_tests {
    use super::*;

    #[test]
    fn preview_keeps_the_same_bgra_colours_as_the_print_bands() {
        let paper = PaperGeometry {
            width_pt: 24.0,
            height_pt: 12.0,
            printable: kitab_print::layout::Rect {
                x: 0.0,
                y: 0.0,
                w: 24.0,
                h: 12.0,
            },
        };
        let render = |_: u32, _: f32, _: u16, roi: PixelRect| {
            let mut pixels = Vec::new();
            for y in roi.y..roi.y + roi.h {
                for x in roi.x..roi.x + roi.w {
                    // Red, blue, green, plus a translucent colour over white.
                    let colour = match (x / 6, y / 6) {
                        (0, _) => [0, 0, 255, 255],
                        (1, _) => [255, 0, 0, 255],
                        (2, _) => [0, 255, 0, 255],
                        _ => [40, 80, 200, 128],
                    };
                    pixels.extend_from_slice(&colour);
                }
            }
            Ok((pixels, roi.w, roi.h))
        };
        for grayscale in [false, true] {
            let settings = PrintSettings {
                grayscale,
                ..Default::default()
            };
            let plan =
                kitab_print::layout::plan(&[(0, PageSize { w: 24.0, h: 12.0 })], paper, &settings)
                    .unwrap();
            let (image, w, h) = preview_bitmap(&plan, 0, &settings, render).unwrap();
            let displayed = RenderImage::new([image::Frame::new(image)]);
            let mut printed = Vec::new();
            for row in (0..h).step_by(5) {
                let (band, _, _) =
                    raster::render_band(&plan, 0, &settings, PREVIEW_DPI, row, 5, render).unwrap();
                printed.extend(band);
            }
            assert_eq!((w, h), (24, 12));
            assert_eq!(displayed.as_bytes(0).unwrap(), printed);
            if !grayscale {
                assert_eq!(&displayed.as_bytes(0).unwrap()[..4], &[0, 0, 255, 255]);
            }
        }
    }

    #[test]
    fn booklet_preview_is_landscape_and_shows_the_folded_pages() {
        let paper = PaperGeometry {
            width_pt: 800.0,
            height_pt: 600.0,
            printable: kitab_print::layout::Rect {
                x: 0.0,
                y: 0.0,
                w: 800.0,
                h: 600.0,
            },
        };
        let settings = PrintSettings {
            mode: PrintMode::Booklet,
            margin_pt: 0.0,
            ..Default::default()
        };
        let page = PageSize { w: 300.0, h: 500.0 };
        let pages: Vec<_> = (0..8).map(|index| (index, page)).collect();
        let plan = kitab_print::layout::plan(&pages, paper, &settings).unwrap();
        // A darker page for a higher index, so a wrong slot is visible.
        let colour = |page: u32| [20 * page as u8, 60, 120, 255];
        let (image, w, h) = preview_bitmap(&plan, 0, &settings, |page, _, _, roi| {
            let mut pixels = Vec::new();
            for _ in 0..roi.w * roi.h {
                pixels.extend_from_slice(&colour(page));
            }
            Ok((pixels, roi.w, roi.h))
        })
        .unwrap();
        assert_eq!((w, h), (800, 600), "a booklet sheet is landscape");
        let bytes = image.as_raw();
        let sample = |x: u32| {
            let index = ((h / 2) * w + x) as usize * 4;
            bytes[index..index + 4].to_vec()
        };
        assert_eq!(
            sample(w / 4),
            colour(7),
            "left of the fold is the last page"
        );
        assert_eq!(
            sample(3 * w / 4),
            colour(0),
            "right of the fold is the first page"
        );
    }

    #[test]
    fn refreshing_a_preview_retains_the_last_completed_image() {
        let image = Arc::new(RenderImage::new([image::Frame::new(
            image::RgbaImage::new(2, 3),
        )]));
        let mut preview = Preview::Ready(PreviewImage {
            image: image.clone(),
            width: 160.0,
            height: 240.0,
        });
        for _ in 0..3 {
            preview.begin();
            let held = preview
                .image()
                .expect("previous sheet stays visible during redraw");
            assert!(Arc::ptr_eq(&held.image, &image));
            assert_eq!((held.width, held.height), (160.0, 240.0));
        }
    }

    #[test]
    fn estimated_paper_rotation_preserves_asymmetric_margins_and_round_trips() {
        let paper = PaperGeometry {
            width_pt: 600.0,
            height_pt: 800.0,
            printable: kitab_print::layout::Rect {
                x: 10.0,
                y: 20.0,
                w: 560.0,
                h: 740.0,
            },
        };
        let landscape = orient_paper(paper, true);
        assert_eq!((landscape.width_pt, landscape.height_pt), (800.0, 600.0));
        assert_eq!(
            landscape.printable,
            kitab_print::layout::Rect {
                x: 40.0,
                y: 10.0,
                w: 740.0,
                h: 560.0,
            }
        );
        assert_eq!(orient_paper(landscape, true), landscape);
        assert_eq!(orient_paper(landscape, false), paper);
    }

    #[test]
    fn typed_percentages_keep_their_physical_size() {
        for (text, expected) in [("125", 125.0), (" 62.5 % ", 62.5), ("100%", 100.0)] {
            assert_eq!(percent_of(text), expected);
        }
    }

    #[test]
    fn invalid_percentages_cannot_silently_print_at_actual_size() {
        for text in ["", "abc", "50%%", "-1", "0", "NaN", "inf", "10001"] {
            let settings = PrintSettings {
                scaling: Scaling::Percent(percent_of(text)),
                ..Default::default()
            };
            assert!(
                kitab_print::layout::plan(
                    &[(0, PageSize { w: 200.0, h: 300.0 })],
                    preview_paper(),
                    &settings
                )
                .is_err(),
                "accepted {text:?}"
            );
        }
    }
}

/// The booklet preview's two caption lines: which physical sheet and side,
/// then the source pages left and right of the fold.
fn booklet_caption(plan: &PrintPlan, index: usize, side: BookletSide) -> (String, String) {
    let Some(face) = plan.sheets.get(index) else {
        return (String::new(), String::new());
    };
    let (sheet, back) = match side {
        BookletSide::Both => (index / 2 + 1, index % 2 == 1),
        BookletSide::Front => (index + 1, false),
        BookletSide::Back => (index + 1, true),
    };
    let mut slots = [tr("Blank page").to_string(), tr("Blank page").to_string()];
    for p in &face.placements {
        let col = usize::from(p.clip.x >= plan.paper.width_pt * 0.5);
        slots[col] = (p.page + 1).to_string();
    }
    (
        trf(
            "Sheet {sheet} · {side}",
            &[
                ("sheet", &sheet.to_string()),
                ("side", tr(if back { "Back side" } else { "Front side" })),
            ],
        ),
        format!("{} | {}", slots[0], slots[1]),
    )
}

/// Fit `w`×`h` inside `max_w`×`max_h`, keeping its shape.
fn fit(w: f32, h: f32, max_w: f32, max_h: f32) -> (f32, f32) {
    let s = (max_w / w).min(max_h / h).min(1.0);
    ((w * s).max(1.0), (h * s).max(1.0))
}

/// A sheet choice: the change, then the plan and its preview.
fn act(ws: &WeakEntity<Workspace>, f: impl Fn(&mut PrintSheet) + 'static) -> Click {
    let ws = ws.clone();
    Box::new(move |_, cx| {
        let _ = ws.update(cx, |ws, cx| {
            if let Some(s) = ws.print.as_mut() {
                if s.busy || s.choosing_printer {
                    return;
                }
                f(s);
            }
            ws.sheet_changed(cx);
        });
    })
}

/// A button that changes the sheet, for [`InteractiveElement::on_click`].
fn act_click(
    ws: &WeakEntity<Workspace>,
    f: impl Fn(&mut PrintSheet) + 'static,
) -> impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static {
    let ws = ws.clone();
    move |_, _, cx| {
        let _ = ws.update(cx, |ws, cx| {
            if let Some(s) = ws.print.as_mut() {
                if s.busy || s.choosing_printer {
                    return;
                }
                f(s);
            }
            ws.sheet_changed(cx);
        });
    }
}

/// The preview's previous/next sheet.
fn step_click(
    ws: &WeakEntity<Workspace>,
    delta: i32,
) -> impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static {
    let ws = ws.clone();
    move |_, _, cx| {
        let _ = ws.update(cx, |ws, cx| ws.preview_step(delta, cx));
    }
}

/// A check row: a box and its name.
fn check_row(
    st: &Style,
    ws: &WeakEntity<Workspace>,
    id: &'static str,
    name: &'static str,
    on: bool,
    f: impl Fn(&mut PrintSheet) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex()
        .items_center()
        .gap(px(6.0))
        .cursor_pointer()
        .text_size(px(12.5))
        .text_color(st.c(|c| c.text))
        .on_click(act_click(ws, f))
        .child(
            div()
                .size(px(14.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(3.0))
                .border_1()
                .border_color(st.c(|c| c.line))
                .text_size(px(10.0))
                .when(on, |d| d.bg(st.c(|c| c.text)).text_color(st.c(|c| c.bg)))
                .child(if on { "✓" } else { "" }),
        )
        .child(tr(name))
}

/// The preview's sheet arrows.
fn arrow(
    st: &Style,
    ws: &WeakEntity<Workspace>,
    id: &'static str,
    glyph: &'static str,
    delta: i32,
) -> impl IntoElement {
    div()
        .id(id)
        .size(px(24.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .bg(st.c(|c| c.raised))
        .shadow(st.elev())
        .cursor_pointer()
        .hover(|d| d.bg(st.raised_hover()))
        .on_click(step_click(ws, delta))
        .child(glyph)
}

/// The gutter choices for N-up and booklet sheets, in points.
fn gutter_row(st: &Style, ws: &WeakEntity<Workspace>, current: f32) -> AnyElement {
    segmented_named(
        "print-gutter",
        [0.0f32, 6.0, 12.0, 18.0]
            .into_iter()
            .map(|pt| {
                let text = if pt == 0.0 {
                    "None".to_string()
                } else {
                    format!("{pt} pt")
                };
                (
                    SharedString::from(text),
                    (current - pt).abs() < 0.01,
                    act(ws, move |s| s.settings.gutter_pt = pt),
                )
            })
            .collect(),
        st,
    )
}

impl Workspace {
    /// Ctrl+P: the print sheet for the active tab.
    pub(super) fn open_print(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.print.is_some() {
            cx.notify();
            return;
        }
        let Some(reader) = self.active_reader().cloned() else {
            return;
        };
        if reader.read(cx).is_markdown() {
            self.menu = None;
            self.menu_closing = None;
            self.prepare_md_print(reader, window, cx);
            return;
        }
        if let Err(why) = reader.read(cx).print_source() {
            self.toast(why, true, None, cx);
            return;
        }
        self.menu = None;
        self.menu_closing = None;
        self.start_print(reader, window, cx);
    }

    /// Explorer's Print (`--print-ui`): the sheet on the active tab, now if
    /// its pages are known, otherwise as soon as the reader reports Opened.
    pub(crate) fn request_print(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let trace = std::env::var_os("KITAB_PRINT_TRACE");
        if let Some(path) = &trace {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(
                    f,
                    "request_print: sheet={} active={}",
                    self.print.is_some(),
                    self.active_reader().is_some()
                );
            }
        }
        if self.print.is_some() {
            return;
        }
        let reader = self.active_reader().cloned();
        let ready = reader
            .as_ref()
            .is_some_and(|r| r.read(cx).is_markdown() || r.read(cx).print_source().is_ok());
        if let Some(path) = &trace {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
            {
                let _ = writeln!(
                    f,
                    "request_print: ready={ready} reader={}",
                    reader.is_some()
                );
            }
        }
        if ready {
            self.open_print(window, cx);
        } else {
            // The window may still be restoring its session or opening the
            // file: the sheet follows the first reader that becomes ready.
            self.print_after_open = true;
        }
    }

    /// Markdown: written as HTML for paper and laid out on A4 by MuPDF, off
    /// the UI thread; then printed like any document.
    fn prepare_md_print(
        &mut self,
        reader: Entity<Reader>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.finish_md_print();
        let Some(paper) = md_paper(&reader, cx) else {
            return;
        };
        let engine: Arc<dyn DocEngine> = self.engine.clone();
        let id = reader.entity_id();
        cx.spawn_in(window, async move |this, cx| {
            let laid = cx
                .background_spawn(async move {
                    paper(engine.as_ref()).map(|(doc, sizes, file)| MdPrint {
                        reader: id,
                        doc,
                        sizes,
                        file,
                    })
                })
                .await;
            let _ = this.update_in(cx, |ws, window, cx| match laid {
                Ok(m) => {
                    ws.md_print = Some(m);
                    ws.start_print(reader, window, cx);
                }
                Err(e) => ws.toast(format!("Couldn't print: {e}"), true, None, cx),
            });
        })
        .detach();
    }

    /// File › Save as PDF… (Markdown): the document laid out on A4 as for
    /// printing, written to a PDF the user names.
    pub(super) fn save_markdown_pdf(&mut self, reader: Entity<Reader>, cx: &mut Context<Self>) {
        let Some(paper) = md_paper(&reader, cx) else {
            self.toast("Save as PDF works on Markdown.", true, None, cx);
            return;
        };
        let src = reader.read(cx).path.clone();
        let name = format!("{}.pdf", super::tools_ui::stem(&src));
        let dir = src.parent().map(|d| d.to_path_buf()).unwrap_or_default();
        let save_rx = cx.prompt_for_new_path(&dir, Some(&name));
        let engine: Arc<dyn DocEngine> = self.engine.clone();
        cx.spawn(async move |this, cx| {
            let picked = save_rx.await;
            if matches!(picked, Ok(Err(_)) | Err(_)) {
                let _ = this.update(cx, |ws, cx| ws.picker_failed(cx));
            }
            let Ok(Ok(Some(mut out))) = picked else {
                return;
            };
            if out.extension().is_none() {
                out.set_extension("pdf");
            }
            let result = cx
                .background_spawn(async move {
                    let (doc, sizes, file) = paper(engine.as_ref())?;
                    let pages: Vec<u32> = (0..sizes.len() as u32).collect();
                    let written = engine.write_pdf(doc, &pages, &out);
                    engine.close(doc);
                    drop_paper(&file);
                    written.map(|n| (out, n))
                })
                .await;
            let _ = this.update(cx, |ws, cx| match result {
                Ok((out, n)) => {
                    let what = if n == 1 {
                        "Saved as a PDF of 1 page:".to_string()
                    } else {
                        format!("Saved as a PDF of {n} pages:")
                    };
                    ws.report(Ok(out), &what, cx)
                }
                Err(e) => ws.report(Err(e), "", cx),
            });
        })
        .detach();
    }

    /// Printing is over (sent, cancelled or failed): let go of Markdown's
    /// paper layout.
    fn finish_md_print(&mut self) {
        if let Some(m) = self.md_print.take() {
            self.engine.close(m.doc);
            drop_paper(&m.file);
        }
    }

    /// What printing `reader` draws from.
    fn print_src(&self, reader: &Entity<Reader>, cx: &gpui::App) -> Result<PrintSrc, String> {
        let r = reader.read(cx);
        let title = r.title().to_string();
        if let Some(m) = self
            .md_print
            .as_ref()
            .filter(|m| m.reader == reader.entity_id())
        {
            return Ok(PrintSrc {
                doc: m.doc,
                sizes: m.sizes.clone(),
                title,
                count: m.sizes.len() as u32,
                current: 0,
            });
        }
        let (doc, sizes) = r.print_source().map_err(str::to_string)?;
        Ok(PrintSrc {
            doc,
            sizes,
            title,
            count: r.page_count() as u32,
            current: r.current_page() as u32,
        })
    }

    /// Open Kitab's settings immediately; discovering a network/default
    /// printer may take time and must not hide the layout controls.
    fn start_print(&mut self, reader: Entity<Reader>, window: &mut Window, cx: &mut Context<Self>) {
        #[cfg(windows)]
        {
            self.open_sheet(reader, None, preview_paper(), window, cx);
            let Some(sheet) = self.print.as_mut() else {
                return;
            };
            sheet.printer_loading = true;
            let serial = sheet.serial;
            cx.spawn(async move |this, cx| {
                let chosen = cx
                    .background_spawn(async {
                        let printer = kitab_print::Printer::default_printer()?;
                        let paper = printer.geometry()?;
                        Ok::<_, String>((printer, paper))
                    })
                    .await;
                let _ = this.update(cx, |ws, cx| {
                    let Some(s) = ws
                        .print
                        .as_mut()
                        .filter(|s| s.serial == serial && s.printer_loading)
                    else {
                        return;
                    };
                    s.printer_loading = false;
                    if let Ok((printer, paper)) = chosen {
                        s.preferred_landscape = paper.width_pt > paper.height_pt;
                        s.paper = paper;
                        s.printer = Some(printer);
                        ws.sheet_changed(cx);
                    }
                    cx.notify();
                });
            })
            .detach();
        }
        #[cfg(not(windows))]
        {
            if kitab_print::native::AVAILABLE && !self.print_no_portal {
                self.print_with_native_dialog(reader, window, cx);
            } else {
                self.toast(
                    "Printing here needs your system's print dialog, which isn't available.",
                    true,
                    None,
                    cx,
                );
            }
        }
    }

    /// Optional system preferences. Cancelling leaves the existing settings
    /// and printer in place. Returning always refreshes the preview before
    /// the user presses Kitab's Print button.
    #[cfg(windows)]
    fn choose_printer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.print.as_mut() else {
            return;
        };
        if s.busy || s.choosing_printer {
            return;
        }
        s.printer_loading = false;
        s.choosing_printer = true;
        let serial = s.serial;
        let owner = owner_of(window);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            // PrintDlgEx needs the UI thread's STA, outside a GPUI update.
            let chosen = kitab_print::Printer::choose(owner, 1);
            let _ = this.update(cx, |ws, cx| {
                let Some(s) = ws.print.as_mut().filter(|s| s.serial == serial) else {
                    return;
                };
                s.choosing_printer = false;
                match chosen {
                    Ok(Some(printer)) => match printer.geometry() {
                        Ok(paper) => {
                            s.preferred_landscape = paper.width_pt > paper.height_pt;
                            s.paper = paper;
                            s.printer = Some(printer);
                            ws.sheet_changed(cx);
                        }
                        Err(e) => {
                            ws.toast(format!("{} {e}", tr("Couldn't print:")), true, None, cx)
                        }
                    },
                    Ok(None) => {}
                    Err(e) => ws.toast(format!("{} {e}", tr("Couldn't print:")), true, None, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The sheet itself, its page selection ready.
    fn open_sheet(
        &mut self,
        reader: Entity<Reader>,
        printer: Option<kitab_print::Printer>,
        paper: PaperGeometry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let page = self
            .print_src(&reader, cx)
            .map_or(1, |s| s.current as usize + 1);
        let percent = new_field("100", false, "100", window, cx);
        let range = new_field(&format!("{page}"), false, "1-3, 7, 10-", window, cx);
        let range_sub = cx.subscribe_in(
            &range,
            window,
            |ws, _, e: &FieldEvent, window, cx| match e {
                FieldEvent::Submit => ws.run_print(window, cx),
                FieldEvent::Cancel => ws.close_print(window, cx),
                FieldEvent::Changed => ws.sheet_changed(cx),
            },
        );
        let percent_sub = {
            let watch = percent.clone();
            cx.subscribe_in(
                &percent,
                window,
                move |ws, _, e: &FieldEvent, window, cx| match e {
                    FieldEvent::Submit => ws.run_print(window, cx),
                    FieldEvent::Cancel => ws.close_print(window, cx),
                    FieldEvent::Changed => {
                        let text = watch.read(cx).text();
                        if let Some(s) = ws.print.as_mut() {
                            s.custom_percent = percent_of(&text);
                            if matches!(s.settings.scaling, Scaling::Percent(_)) {
                                s.settings.scaling = Scaling::Percent(s.custom_percent);
                            }
                        }
                        ws.sheet_changed(cx);
                    }
                },
            )
        };
        self.print_serial += 1;
        self.print = Some(PrintSheet {
            reader,
            which: Which::All,
            subset: Subset::All,
            reverse: false,
            range,
            percent,
            custom_percent: 100.0,
            settings: initial_print_settings(),
            preferred_landscape: paper.width_pt > paper.height_pt,
            paper,
            printer,
            printer_loading: false,
            choosing_printer: false,
            plan: None,
            plan_error: None,
            preview: Preview::Empty,
            preview_sheet: 0,
            preview_generation: 0,
            preview_cancel: Arc::new(AtomicBool::new(false)),
            busy: false,
            exporting: false,
            cancel: Arc::new(AtomicBool::new(false)),
            serial: self.print_serial,
            _range: range_sub,
            _percent: percent_sub,
        });
        self.refresh_plan(cx);
        self.start_preview(cx);
        cx.notify();
        // Smoke-test hook: the real panel path, minus the system save dialog.
        // Only read from the environment; the product never sets it.
        if let Some(path) = std::env::var_os("KITAB_PRINT_EXPORT") {
            self.export_print_pdf_at(Some(std::path::PathBuf::from(path)), cx);
        }
    }

    /// A choice changed: the plan and its preview follow.
    fn sheet_changed(&mut self, cx: &mut Context<Self>) {
        self.refresh_plan(cx);
        self.start_preview(cx);
    }

    pub(super) fn close_print(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.print.as_ref() else {
            return;
        };
        if s.choosing_printer {
            return;
        }
        if s.busy {
            s.cancel.store(true, Ordering::Relaxed);
            self.toast(
                tr(if s.exporting {
                    "Stopping PDF export…"
                } else {
                    "Stopping the printer…"
                }),
                false,
                None,
                cx,
            );
            return;
        }
        self.exit_modal("print", window, cx, |ws, window, cx| {
            if let Some(s) = ws.print.take() {
                s.cancel.store(true, Ordering::Relaxed);
                s.preview_cancel.store(true, Ordering::Relaxed);
                ws.finish_md_print();
                ws.refocus(window, cx);
                cx.notify();
            }
        });
    }

    /// The pages the sheet asks for (0-based), or why it can't have them.
    fn chosen_pages(&self, cx: &gpui::App) -> Result<Vec<u32>, String> {
        let Some(s) = self.print.as_ref() else {
            return Err(String::new());
        };
        let src = self.print_src(&s.reader, cx)?;
        let count = src.count;
        let base: Vec<u32> = match s.which {
            Which::All => (0..count).collect(),
            Which::Current => vec![src.current.min(count.saturating_sub(1))],
            Which::Range => parse_page_ranges(&s.range.read(cx).text(), count)?,
        };
        if base.is_empty() {
            return Err("There are no pages to print.".into());
        }
        let mut pages: Vec<u32> = base
            .into_iter()
            .filter(|page| match s.subset {
                Subset::All => true,
                Subset::Odd => (page + 1) % 2 == 1,
                Subset::Even => (page + 1) % 2 == 0,
            })
            .collect();
        if pages.is_empty() {
            return Err("That leaves no pages to print.".into());
        }
        if s.reverse {
            pages.reverse();
        }
        Ok(pages)
    }

    /// Lay the chosen pages out on the printer's paper.
    fn refresh_plan(&mut self, cx: &mut Context<Self>) {
        if self.print.is_none() {
            return;
        }
        let pages = match self.chosen_pages(cx) {
            Ok(pages) => pages,
            Err(e) => {
                if let Some(s) = self.print.as_mut() {
                    s.plan = None;
                    s.plan_error = Some(e);
                }
                return;
            }
        };
        let Some(reader) = self.print.as_ref().map(|s| s.reader.clone()) else {
            return;
        };
        let Ok(src) = self.print_src(&reader, cx) else {
            return;
        };
        let input: Vec<(u32, PageSize)> = pages
            .iter()
            .map(|&page| {
                let size = src
                    .sizes
                    .get(page as usize)
                    .copied()
                    .unwrap_or(kitab_core::SizePt { w: 612.0, h: 792.0 });
                (
                    page,
                    PageSize {
                        w: size.w,
                        h: size.h,
                    },
                )
            })
            .collect();
        let Some(sheet) = self.print.as_mut() else {
            return;
        };
        let landscape = sheet.settings.mode == PrintMode::Booklet || sheet.preferred_landscape;
        #[cfg(windows)]
        if let Some(printer) = sheet.printer.as_mut() {
            match printer.set_landscape(landscape) {
                Ok(paper) => sheet.paper = paper,
                Err(error) => {
                    sheet.plan = None;
                    sheet.plan_error = Some(error);
                    return;
                }
            }
        } else {
            sheet.paper = orient_paper(sheet.paper, landscape);
        }
        #[cfg(not(windows))]
        {
            sheet.paper = orient_paper(sheet.paper, landscape);
        }
        match kitab_print::layout::plan(&input, sheet.paper, &sheet.settings) {
            Ok(plan) => {
                sheet.preview_sheet = sheet.preview_sheet.min(plan.sheets.len().saturating_sub(1));
                sheet.plan = Some(plan);
                sheet.plan_error = None;
            }
            Err(e) => {
                sheet.plan = None;
                sheet.plan_error = Some(e);
            }
        }
    }

    /// Draw the sheet the preview is on, off the UI thread.
    fn start_preview(&mut self, cx: &mut Context<Self>) {
        let Some(reader) = self.print.as_ref().map(|s| s.reader.clone()) else {
            return;
        };
        let Ok(src) = self.print_src(&reader, cx) else {
            return;
        };
        let engine: Arc<dyn DocEngine> = self.engine.clone();
        let Some(sheet) = self.print.as_mut() else {
            return;
        };
        sheet.preview_cancel.store(true, Ordering::Relaxed);
        sheet.preview_cancel = Arc::new(AtomicBool::new(false));
        let stop = sheet.preview_cancel.clone();
        let wanted: Wanted = Arc::new(move || !stop.load(Ordering::Relaxed));
        sheet.preview_generation = sheet.preview_generation.wrapping_add(1);
        let generation = sheet.preview_generation;
        let serial = sheet.serial;
        let Some(plan) = sheet.plan.clone() else {
            sheet.preview = Preview::Failed(sheet.plan_error.clone().unwrap_or_default());
            cx.notify();
            return;
        };
        let index = sheet.preview_sheet.min(plan.sheets.len().saturating_sub(1));
        let settings = sheet.settings.clone();
        sheet.preview.begin();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let drawn = cx
                .background_spawn(async move {
                    render_preview(&plan, index, &settings, engine.as_ref(), src.doc, wanted)
                })
                .await;
            let _ = this.update(cx, |ws, cx| {
                if ws
                    .print
                    .as_ref()
                    .is_none_or(|s| s.serial != serial || s.preview_generation != generation)
                {
                    return;
                }
                let (image, width, height) = match drawn {
                    Ok((image, w, h)) => {
                        let (dw, dh) = fit(w as f32, h as f32, PREVIEW_W, PREVIEW_H);
                        (
                            Arc::new(RenderImage::new([image::Frame::new(image)])),
                            dw,
                            dh,
                        )
                    }
                    Err(e) => {
                        if let Some(s) = ws.print.as_mut() {
                            s.preview = Preview::Failed(e);
                        }
                        cx.notify();
                        return;
                    }
                };
                if let Some(s) = ws.print.as_mut() {
                    s.preview = Preview::Ready(PreviewImage {
                        image,
                        width,
                        height,
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn preview_step(&mut self, delta: i32, cx: &mut Context<Self>) {
        if let Some(s) = self.print.as_mut() {
            let count = s.plan.as_ref().map_or(1, |p| p.sheets.len()).max(1);
            let at = (s.preview_sheet as i32 + delta).clamp(0, (count - 1) as i32);
            s.preview_sheet = at as usize;
        }
        self.start_preview(cx);
    }

    /// Print the plan through the platform printer, band by band.
    fn run_print(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_plan(cx);
        let Some(sheet) = self.print.as_ref() else {
            return;
        };
        if sheet.busy || sheet.choosing_printer {
            return;
        }
        #[cfg(windows)]
        if sheet.printer.is_none() {
            self.choose_printer(window, cx);
            return;
        }
        let serial = sheet.serial;
        let Some(plan) = sheet.plan.clone() else {
            let why = sheet
                .plan_error
                .clone()
                .unwrap_or_else(|| "This sheet can't be printed.".to_string());
            self.toast(why, true, None, cx);
            return;
        };
        let settings = sheet.settings.clone();
        let reader = sheet.reader.clone();
        let cancel = sheet.cancel.clone();
        let Ok(src) = self.print_src(&reader, cx) else {
            return;
        };
        let title = src.title.clone();
        #[cfg(not(windows))]
        {
            let _ = (window, plan, settings, cancel, title, src);
            self.toast(
                "Printing on this system comes in a later version of Kitab.",
                true,
                None,
                cx,
            );
        }
        #[cfg(windows)]
        {
            let Some(mut printer) = self.print.as_mut().and_then(|s| s.printer.take()) else {
                self.toast("Choose a printer first.", true, None, cx);
                return;
            };
            if let Some(s) = self.print.as_mut() {
                s.busy = true;
                s.cancel.store(false, Ordering::Relaxed);
            }
            let engine: Arc<dyn DocEngine> = self.engine.clone();
            cx.spawn_in(window, async move |this, cx| {
                let (tx, rx) = smol::channel::unbounded::<(usize, usize)>();
                let watcher = this.clone();
                cx.spawn(async move |cx| {
                    while let Ok((done, total)) = rx.recv().await {
                        let _ = watcher.update(cx, |ws, cx| {
                            if ws.print.as_ref().is_none_or(|s| s.serial != serial) {
                                return;
                            }
                            ws.progress_toast(
                                trf(
                                    "Printing side {done} of {total}…",
                                    &[("done", &done.to_string()), ("total", &total.to_string())],
                                ),
                                done,
                                total,
                                cx,
                            )
                        });
                    }
                })
                .detach();
                let stop = cancel.clone();
                let doc = src.doc;
                let job = cx.background_spawn(async move {
                    let result = kitab_print::print_sheets_when(
                        &mut printer,
                        &plan,
                        &settings,
                        &title,
                        None,
                        |page, scale, rotation, roi| {
                            if stop.load(Ordering::Relaxed) {
                                return Err("Printing was cancelled.".to_string());
                            }
                            let request = RenderRequest {
                                page,
                                scale,
                                rotation,
                                tile: Some(TilePx {
                                    x: roi.x,
                                    y: roi.y,
                                    w: roi.w,
                                    h: roi.h,
                                }),
                                // Never stale: a view change mustn't drop a page.
                                generation: u64::MAX,
                            };
                            let wanted: Wanted = {
                                let stop = stop.clone();
                                Arc::new(move || !stop.load(Ordering::Relaxed))
                            };
                            match engine.render_print_when(doc, request, wanted)? {
                                Some(bitmap) if bitmap.width == roi.w && bitmap.height == roi.h => {
                                    Ok((bitmap.bgra, bitmap.width, bitmap.height))
                                }
                                Some(_) => Err("the page came back the wrong size".to_string()),
                                None => Err("it didn't draw".to_string()),
                            }
                        },
                        |done, total| {
                            let _ = tx.send_blocking((done, total));
                        },
                        || !stop.load(Ordering::Relaxed),
                    );
                    (printer, result)
                });
                let (printer, result) = job.await;
                let _ = this.update_in(cx, |ws, window, cx| {
                    if let Some(s) = ws.print.as_mut().filter(|s| s.serial == serial) {
                        s.printer = Some(printer);
                        ws.print_finished(result, window, cx);
                    }
                });
            })
            .detach();
            cx.notify();
        }
    }

    /// Export the very same sheets as the preview through MuPDF's PDF device.
    /// Keep the document and panel alive until the worker has acknowledged Stop.
    fn export_print_pdf(&mut self, cx: &mut Context<Self>) {
        self.export_print_pdf_at(None, cx);
    }

    /// [`Workspace::export_print_pdf`], to `out` instead of asking for a name
    /// (the smoke-test hook passes one; the button passes `None`).
    fn export_print_pdf_at(&mut self, out: Option<std::path::PathBuf>, cx: &mut Context<Self>) {
        let Some(sheet) = self.print.as_ref() else {
            return;
        };
        if sheet.busy || sheet.choosing_printer {
            return;
        }
        let (marks, edits) = sheet.reader.read(cx).pending_marks();
        if !marks.is_empty() || !edits.is_empty() {
            self.toast(
                tr("Save your annotations before exporting the print layout."),
                true,
                None,
                cx,
            );
            return;
        }
        if sheet.settings.grayscale {
            self.toast(tr("Turn off Grayscale to export a vector PDF. Grayscale printing is available with the Print button."), true, None, cx);
            return;
        }
        let Some(plan) = sheet.plan.clone() else {
            return;
        };
        let src = match self.print_src(&sheet.reader, cx) {
            Ok(src) => src,
            Err(e) => {
                self.toast(e, true, None, cx);
                return;
            }
        };
        let path = sheet.reader.read(cx).path.clone();
        let dir = path.parent().map(|p| p.to_path_buf()).unwrap_or_default();
        let name = format!("{} (print).pdf", super::tools_ui::stem(&path));
        let serial = sheet.serial;
        let cancel = sheet.cancel.clone();
        let Some(sheet) = self.print.as_mut() else {
            return;
        };
        sheet.busy = true;
        sheet.exporting = true;
        // A default-printer result arriving during the save picker must not
        // change the paper after this plan has been captured.
        sheet.printer_loading = false;
        cancel.store(false, Ordering::Relaxed);
        let save_rx = out
            .is_none()
            .then(|| cx.prompt_for_new_path(&dir, Some(&name)));
        let engine: Arc<dyn DocEngine> = self.engine.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (out, picker_failed) = match out {
                Some(fixed) => {
                    let mut fixed = fixed;
                    if fixed.extension().is_none() {
                        fixed.set_extension("pdf");
                    }
                    (Some(fixed), false)
                }
                None => {
                    let picked = save_rx
                        .expect("the picker exists when no path was given")
                        .await;
                    let failed = matches!(picked, Ok(Err(_)) | Err(_));
                    let out = match picked {
                        Ok(Ok(Some(mut out))) if !cancel.load(Ordering::Relaxed) => {
                            if out.extension().is_none() {
                                out.set_extension("pdf");
                            }
                            Some(out)
                        }
                        _ => None,
                    };
                    (out, failed)
                }
            };
            let result = if let Some(out) = out {
                let stop = cancel.clone();
                let _ = this.update(cx, |ws, cx| {
                    if ws.print.as_ref().is_some_and(|s| s.serial == serial) {
                        ws.toast(tr("Exporting vector PDF…"), false, None, cx);
                    }
                });
                Some(
                    cx.background_spawn(async move {
                        let wanted: Wanted = Arc::new(move || !stop.load(Ordering::Relaxed));
                        engine
                            .export_print_pdf_when(src.doc, &plan, false, &out, wanted)
                            .map(|saved| (saved, out))
                    })
                    .await,
                )
            } else {
                None
            };
            let _ = this.update(cx, |ws, cx| {
                let Some(sheet) = ws.print.as_mut().filter(|s| s.serial == serial) else {
                    return;
                };
                sheet.busy = false;
                sheet.exporting = false;
                ws.end_progress(cx);
                if picker_failed {
                    ws.picker_failed(cx);
                } else {
                    match result {
                        Some(Ok((true, out))) => {
                            ws.report(Ok(out), tr("Saved vector print PDF to"), cx)
                        }
                        Some(Err(e)) if !cancel.load(Ordering::Relaxed) => {
                            ws.toast(
                                format!("{} {e}", tr("Couldn't export PDF:")),
                                true,
                                None,
                                cx,
                            );
                        }
                        _ => {}
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The job came back: say what happened and close the sheet on success.
    fn print_finished(
        &mut self,
        result: Result<usize, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cancelled = self
            .print
            .as_ref()
            .is_some_and(|s| s.cancel.load(Ordering::Relaxed));
        if let Some(s) = self.print.as_mut() {
            s.busy = false;
        }
        match result {
            Ok(n) => {
                self.toast(
                    trf(
                        "Sent {count} sides to the printer.",
                        &[("count", &n.to_string())],
                    ),
                    false,
                    None,
                    cx,
                );
                self.close_print(window, cx);
            }
            Err(e) if cancelled || e.contains("cancelled") => {
                self.end_progress(cx);
                cx.notify();
            }
            Err(e) => self.toast(format!("{} {e}", tr("Couldn't print:")), true, None, cx),
        }
    }

    pub(super) fn print_view(
        &mut self,
        st: &Style,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let viewport = window.viewport_size();
        let panel_width = (f32::from(viewport.width) - 32.0).clamp(320.0, 860.0);
        let panel_height = (f32::from(viewport.height) - 32.0).clamp(200.0, 650.0);
        let narrow = panel_width < 800.0;
        let sheet = self.print.as_ref()?;
        let serial = sheet.serial;
        let title = sheet.reader.read(cx).title().to_string();
        let count = self.print_src(&sheet.reader, cx).map_or(0, |s| s.count);
        let busy = sheet.busy;
        let sheets = sheet.plan.as_ref().map_or(0, |p| p.sheets.len());
        let bad = sheet.plan.is_none();
        let note = match (&sheet.plan, &sheet.plan_error) {
            (Some(p), _) => trf(
                "{count} output sides on this paper",
                &[("count", &p.sheets.len().to_string())],
            ),
            (None, Some(e)) => e.clone(),
            _ => String::new(),
        };
        let paper_size = format!(
            "{:.0} × {:.0} mm",
            sheet.paper.width_pt / 72.0 * 25.4,
            sheet.paper.height_pt / 72.0 * 25.4
        );
        #[cfg(windows)]
        let printer_name = sheet.printer.as_ref().map(|p| p.name());
        #[cfg(not(windows))]
        let printer_name: Option<&str> = None;
        let printer_ready = printer_name.is_some() || busy;
        let paper = if let Some(name) = printer_name {
            format!("{name} · {paper_size}")
        } else if sheet.printer_loading {
            tr("Reading the default printer…").to_string()
        } else if busy {
            tr("Printing…").to_string()
        } else {
            trf("No printer selected · {paper}", &[("paper", &paper_size)])
        };
        let s = &sheet.settings;
        let booklet_caption = if s.mode == PrintMode::Booklet {
            sheet
                .plan
                .as_ref()
                .map(|plan| booklet_caption(plan, sheet.preview_sheet, s.booklet_side))
        } else {
            None
        };
        let ws = cx.weak_entity();
        let label = |t: &'static str| {
            div()
                .w(px(72.0))
                .flex_none()
                .text_size(px(12.5))
                .text_color(st.c(|c| c.muted))
                .child(tr(t))
        };
        let row = |name: &'static str, control: AnyElement| {
            div()
                .flex()
                .items_center()
                .gap(px(12.0))
                .child(label(name))
                .child(control)
        };
        let which = segmented_named(
            "print-pages",
            vec![
                (
                    SharedString::from("All"),
                    sheet.which == Which::All,
                    act(&ws, |s| s.which = Which::All),
                ),
                (
                    SharedString::from("This page"),
                    sheet.which == Which::Current,
                    act(&ws, |s| s.which = Which::Current),
                ),
                (
                    SharedString::from("Pages…"),
                    sheet.which == Which::Range,
                    act(&ws, |s| s.which = Which::Range),
                ),
            ],
            st,
        );
        let subset = segmented_named(
            "print-subset",
            vec![
                (
                    SharedString::from("All"),
                    sheet.subset == Subset::All,
                    act(&ws, |s| s.subset = Subset::All),
                ),
                (
                    SharedString::from("Odd"),
                    sheet.subset == Subset::Odd,
                    act(&ws, |s| s.subset = Subset::Odd),
                ),
                (
                    SharedString::from("Even"),
                    sheet.subset == Subset::Even,
                    act(&ws, |s| s.subset = Subset::Even),
                ),
            ],
            st,
        );
        let mode = segmented_named(
            "print-mode",
            vec![
                (
                    SharedString::from("1 page"),
                    s.mode == PrintMode::Size,
                    act(&ws, |s| s.settings.mode = PrintMode::Size),
                ),
                (
                    SharedString::from("N-up"),
                    s.mode == PrintMode::Nup,
                    act(&ws, |s| s.settings.mode = PrintMode::Nup),
                ),
                (
                    SharedString::from("Booklet"),
                    s.mode == PrintMode::Booklet,
                    act(&ws, |s| s.settings.mode = PrintMode::Booklet),
                ),
                (
                    SharedString::from("Poster"),
                    s.mode == PrintMode::Poster,
                    act(&ws, |s| s.settings.mode = PrintMode::Poster),
                ),
            ],
            st,
        );
        let margin = segmented_named(
            "print-margin",
            [0.0f32, 6.0, 12.0, 18.0]
                .into_iter()
                .map(|pt| {
                    let text = if pt == 0.0 {
                        "None".to_string()
                    } else {
                        format!("{pt} pt")
                    };
                    (
                        SharedString::from(text),
                        (s.margin_pt - pt).abs() < 0.01,
                        act(&ws, move |s| s.settings.margin_pt = pt),
                    )
                })
                .collect(),
            st,
        );
        let dpi = segmented_named(
            "print-dpi",
            [150u32, 300, 600]
                .into_iter()
                .map(|d| {
                    (
                        SharedString::from(format!("{d} dpi")),
                        s.dpi == d,
                        act(&ws, move |s| s.settings.dpi = d),
                    )
                })
                .collect(),
            st,
        );
        let scale = segmented_named(
            "print-scale",
            vec![
                (
                    SharedString::from("Fit"),
                    s.scaling == Scaling::Fit,
                    act(&ws, |s| s.settings.scaling = Scaling::Fit),
                ),
                (
                    SharedString::from("Actual"),
                    s.scaling == Scaling::Actual,
                    act(&ws, |s| s.settings.scaling = Scaling::Actual),
                ),
                (
                    SharedString::from("Shrink"),
                    s.scaling == Scaling::Shrink,
                    act(&ws, |s| s.settings.scaling = Scaling::Shrink),
                ),
                (
                    SharedString::from("Custom"),
                    matches!(s.scaling, Scaling::Percent(_)),
                    act(&ws, |s| {
                        s.settings.scaling = Scaling::Percent(s.custom_percent)
                    }),
                ),
            ],
            st,
        );
        // This viewport has the same footprint for every paper orientation and
        // preview state. An old image remains visible until its replacement arrives.
        let preview = div()
            .id("print-preview")
            .relative()
            .w(px(PREVIEW_W))
            .h(px(PREVIEW_H))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .children(sheet.preview.image().map(|p| {
                div()
                    .w(px(p.width))
                    .h(px(p.height))
                    .flex_none()
                    .border_1()
                    .border_color(st.c(|c| c.line))
                    .child(gpui::img(ImageSource::Render(p.image.clone())).size_full())
            }))
            .children(match &sheet.preview {
                Preview::Busy(_) => Some(
                    div()
                        .absolute()
                        .bottom_0()
                        .w_full()
                        .py(px(4.0))
                        .text_center()
                        .bg(st.c(|c| c.raised))
                        .text_size(px(12.0))
                        .text_color(st.c(|c| c.muted))
                        .child(tr("Drawing the sheet…"))
                        .into_any_element(),
                ),
                Preview::Failed(e) => Some(
                    div()
                        .p(px(16.0))
                        .text_size(px(12.0))
                        .text_color(st.c(|c| c.bad))
                        .child(e.clone())
                        .into_any_element(),
                ),
                _ => None,
            });
        let field = |id: &'static str, entity: Entity<TextField>, bad: bool| {
            div()
                .id(id)
                .flex_1()
                .min_w_0()
                .px(px(10.0))
                .py(px(4.0))
                .rounded(st.px(|m| m.control_radius))
                .bg(st.c(|c| c.hover))
                .border_1()
                .border_color(if bad {
                    st.c(|c| c.bad)
                } else {
                    st.c(|c| c.line)
                })
                .child(entity)
        };
        let mut controls = div()
            .flex()
            .flex_col()
            .gap(px(9.0))
            .flex_1()
            .min_w_0()
            .child(row("Pages", which))
            .child(row(
                "Subset",
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(subset)
                    .child(check_row(
                        st,
                        &ws,
                        "print-reverse",
                        "Reverse",
                        sheet.reverse,
                        |s| s.reverse = !s.reverse,
                    ))
                    .into_any_element(),
            ))
            .child(row("Layout", mode));
        if sheet.which == Which::Range {
            controls = controls.child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(12.0))
                    .child(div().w(px(72.0)).flex_none())
                    .child(field("print-range", sheet.range.clone(), bad)),
            );
        }
        match s.mode {
            PrintMode::Size => {
                controls = controls.child(row(
                    "Scale",
                    div()
                        .flex()
                        .items_center()
                        .gap(px(10.0))
                        .child(scale)
                        .children(matches!(s.scaling, Scaling::Percent(_)).then(|| {
                            div()
                                .w(px(70.0))
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded(st.px(|m| m.control_radius))
                                .bg(st.c(|c| c.hover))
                                .border_1()
                                .border_color(st.c(|c| c.line))
                                .child(sheet.percent.clone())
                        }))
                        .into_any_element(),
                ));
            }
            PrintMode::Nup => {
                controls = controls
                    .child(row(
                        "Per sheet",
                        segmented_named(
                            "print-nup",
                            [2u32, 4, 6, 9, 16]
                                .into_iter()
                                .map(|n| {
                                    (
                                        SharedString::from(n.to_string()),
                                        s.nup == n,
                                        act(&ws, move |s| s.settings.nup = n),
                                    )
                                })
                                .collect(),
                            st,
                        ),
                    ))
                    .child(row(
                        "Order",
                        segmented_named(
                            "print-order",
                            vec![
                                (
                                    SharedString::from("Rows"),
                                    s.order == PageOrder::Horizontal,
                                    act(&ws, |s| s.settings.order = PageOrder::Horizontal),
                                ),
                                (
                                    SharedString::from("Rows ←"),
                                    s.order == PageOrder::HorizontalReverse,
                                    act(&ws, |s| s.settings.order = PageOrder::HorizontalReverse),
                                ),
                                (
                                    SharedString::from("Columns"),
                                    s.order == PageOrder::Vertical,
                                    act(&ws, |s| s.settings.order = PageOrder::Vertical),
                                ),
                                (
                                    SharedString::from("Columns ↑"),
                                    s.order == PageOrder::VerticalReverse,
                                    act(&ws, |s| s.settings.order = PageOrder::VerticalReverse),
                                ),
                            ],
                            st,
                        ),
                    ))
                    .child(row("Gutter", gutter_row(st, &ws, s.gutter_pt)))
                    .child(row(
                        "Border",
                        check_row(st, &ws, "print-border", "Around each page", s.border, |s| {
                            s.settings.border = !s.settings.border
                        })
                        .into_any_element(),
                    ));
            }
            PrintMode::Booklet => {
                controls = controls
                    .child(row(
                        "Binding",
                        segmented_named(
                            "print-binding",
                            vec![
                                (
                                    SharedString::from("Left"),
                                    s.binding == Binding::Left,
                                    act(&ws, |s| s.settings.binding = Binding::Left),
                                ),
                                (
                                    SharedString::from("Right"),
                                    s.binding == Binding::Right,
                                    act(&ws, |s| s.settings.binding = Binding::Right),
                                ),
                            ],
                            st,
                        ),
                    ))
                    .child(row(
                        "Sides",
                        segmented_named(
                            "print-sides",
                            vec![
                                (
                                    SharedString::from("Both"),
                                    s.booklet_side == BookletSide::Both,
                                    act(&ws, |s| s.settings.booklet_side = BookletSide::Both),
                                ),
                                (
                                    SharedString::from("Fronts"),
                                    s.booklet_side == BookletSide::Front,
                                    act(&ws, |s| s.settings.booklet_side = BookletSide::Front),
                                ),
                                (
                                    SharedString::from("Backs"),
                                    s.booklet_side == BookletSide::Back,
                                    act(&ws, |s| s.settings.booklet_side = BookletSide::Back),
                                ),
                            ],
                            st,
                        ),
                    ))
                    .child(row("Gutter", gutter_row(st, &ws, s.gutter_pt)));
            }
            PrintMode::Poster => {
                controls = controls
                    .child(row(
                        "Poster size",
                        segmented_named(
                            "print-poster",
                            [100.0f32, 200.0, 400.0, 800.0]
                                .into_iter()
                                .map(|p| {
                                    (
                                        SharedString::from(format!("{p:.0}%")),
                                        (s.poster_percent - p).abs() < 0.01,
                                        act(&ws, move |s| s.settings.poster_percent = p),
                                    )
                                })
                                .collect(),
                            st,
                        ),
                    ))
                    .child(row(
                        "Overlap",
                        segmented_named(
                            "print-overlap",
                            [0.0f32, 5.0, 10.0, 20.0]
                                .into_iter()
                                .map(|p| {
                                    (
                                        SharedString::from(format!("{p:.0} pt")),
                                        (s.overlap_pt - p).abs() < 0.01,
                                        act(&ws, move |s| s.settings.overlap_pt = p),
                                    )
                                })
                                .collect(),
                            st,
                        ),
                    ))
                    .child(row(
                        "Marks",
                        div()
                            .flex()
                            .items_center()
                            .gap(px(14.0))
                            .child(check_row(
                                st,
                                &ws,
                                "print-cut",
                                "Cut marks",
                                s.cut_marks,
                                |s| s.settings.cut_marks = !s.settings.cut_marks,
                            ))
                            .child(check_row(
                                st,
                                &ws,
                                "print-labels",
                                "Labels",
                                s.labels,
                                |s| s.settings.labels = !s.settings.labels,
                            ))
                            .into_any_element(),
                    ));
            }
        }
        controls = controls
            .child(row("Margins", margin))
            .child(row(
                "Quality",
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .child(dpi)
                    .child(check_row(
                        st,
                        &ws,
                        "print-gray",
                        "Grayscale",
                        s.grayscale,
                        |s| s.settings.grayscale = !s.settings.grayscale,
                    ))
                    .into_any_element(),
            ))
            .child(row(
                "Pages turn",
                div()
                    .flex()
                    .items_center()
                    .gap(px(14.0))
                    .children((s.mode != PrintMode::Booklet).then(|| check_row(
                        st,
                        &ws,
                        "print-turn",
                        "To match the paper",
                        s.auto_rotate,
                        |s| s.settings.auto_rotate = !s.settings.auto_rotate,
                    )))
                    .child(check_row(
                        st,
                        &ws,
                        "print-center",
                        "Centered",
                        s.center,
                        |s| s.settings.center = !s.settings.center,
                    ))
                    .into_any_element(),
            ))
            .child(row(
                "Printer",
                div()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.5))
                            .text_color(st.c(|c| c.text))
                            .child(paper),
                    )
                    .child(
                        div()
                            .id("print-choose")
                            .flex_none()
                            .h(px(24.0))
                            .px(px(10.0))
                            .flex()
                            .items_center()
                            .rounded(st.px(|m| m.control_radius))
                            .bg(st.c(|c| c.raised))
                            .shadow(st.elev())
                            .cursor_pointer()
                            .text_size(px(12.0))
                            .hover(|d| d.bg(st.raised_hover()))
                            .on_click(cx.listener(|ws, _, window, cx| {
                                #[cfg(windows)]
                                ws.choose_printer(window, cx);
                                #[cfg(not(windows))]
                                let _ = (ws, window, cx);
                            }))
                            .child(tr("Printer settings…")),
                    )
                    .into_any_element(),
            ))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(if bad {
                        st.c(|c| c.bad)
                    } else {
                        st.c(|c| c.faint)
                    })
                    .child(note),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(st.c(|c| c.muted))
                    .child(tr(if printer_ready {
                        "Paper, orientation, copies and duplex are set in Printer settings. Confirming that dialog updates the preview; Kitab's Print button sends the job."
                    } else {
                        "A4 preview only. Choose a printer to preview its actual paper and margins."
                    })),
            )
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(st.c(|c| c.muted))
                    .child(tr("Export PDF uses this paper and layout, preserving source text and paths. Source images keep their original detail; DPI applies to printer output only.")),
            )
            .children((s.mode == PrintMode::Booklet).then(|| {
                div()
                    .text_size(px(11.5))
                    .text_color(st.c(|c| c.muted))
                    .child(tr("Booklets use landscape paper and keep every page upright. Both outputs front/back pairs; for automatic duplex choose short-edge flipping in Printer settings. For manual duplex print Fronts, reinsert the stack, then print Backs. Test one sheet first."))
            }));
        // The buttons scroll with the settings: on a short window the footer
        // would otherwise sit below the panel's visible bottom edge.
        let controls = controls.child(
            div()
                .flex()
                .flex_none()
                .justify_end()
                .gap(px(8.0))
                .child(
                    dialog_button(
                        st,
                        "print-cancel",
                        tr(if busy { "Stop" } else { "Cancel" }),
                        false,
                    )
                    .on_click(cx.listener(|ws, _, window, cx| ws.close_print(window, cx))),
                )
                .child(
                    dialog_button(
                        st,
                        "print-export-pdf",
                        tr(if busy && sheet.exporting {
                            "Exporting…"
                        } else {
                            "Export PDF…"
                        }),
                        false,
                    )
                    .when(bad || busy || sheet.choosing_printer, |b| b.opacity(0.45))
                    .on_click(cx.listener(|ws, _, _, cx| ws.export_print_pdf(cx))),
                )
                .child(
                    dialog_button(
                        st,
                        "print-go",
                        tr(if busy && sheet.exporting {
                            "Exporting…"
                        } else if busy {
                            "Printing…"
                        } else if printer_ready {
                            "Print"
                        } else {
                            "Choose printer…"
                        }),
                        true,
                    )
                    .when(bad || busy, |b| b.opacity(0.45))
                    .on_click(cx.listener(|ws, _, window, cx| ws.run_print(window, cx))),
                ),
        );
        let panel = div()
            .id("print-sheet")
            .w(px(panel_width))
            .h(px(panel_height))
            .flex()
            .flex_col()
            .gap(px(14.0))
            .p(px(22.0))
            .rounded(px(16.0))
            .bg(st.c(|c| c.raised))
            .shadow(st.modal())
            .border_1()
            .border_color(st.c(|c| c.line))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(st.c(|c| c.text))
                            .child(tr("Print")),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(st.c(|c| c.muted))
                            .child(trf(
                                "{title} ({count} pages)",
                                &[("title", &title), ("count", &count.to_string())],
                            )),
                    ),
            )
            .child(
                div()
                    .id("print-body")
                    .flex()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .overflow_y_scroll()
                    .gap(px(18.0))
                    .items_start()
                    .when(narrow, |d| d.flex_col())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(8.0))
                            .flex_none()
                            .child(preview)
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(8.0))
                                    .child(arrow(st, &ws, "print-prev", "‹", -1))
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(st.c(|c| c.muted))
                                            .child(trf(
                                                "Side {current} of {total}",
                                                &[
                                                    (
                                                        "current",
                                                        &(sheet.preview_sheet + 1).to_string(),
                                                    ),
                                                    ("total", &sheets.max(1).to_string()),
                                                ],
                                            )),
                                    )
                                    .child(arrow(st, &ws, "print-next", "›", 1)),
                            )
                            .children(booklet_caption.map(|(side, pages)| {
                                div()
                                    .w(px(PREVIEW_W))
                                    .flex()
                                    .flex_col()
                                    .text_center()
                                    .text_size(px(12.0))
                                    .text_color(st.c(|c| c.muted))
                                    .child(side)
                                    .child(pages)
                            })),
                    )
                    .child(controls),
            );
        Some(self.modal_layer(
            "print",
            serial,
            panel.into_any_element(),
            st,
            Self::close_print,
            cx,
        ))
    }
}

/// One sheet's preview: the whole physical sheet at [`PREVIEW_DPI`].
/// The sheet's starting layout. Injected mouse input never reaches a GPUI
/// window here, so window smokes open the layout under test directly.
/// `KITAB_PRINT_MODE=booklet|nup4|nup9|poster` picks a starting mode instead of
/// clicking it; without the variable the sheet starts at one page as usual.
fn initial_print_settings() -> PrintSettings {
    let mut settings = PrintSettings::default();
    let requested = std::env::var("KITAB_PRINT_MODE")
        .unwrap_or_default()
        .to_ascii_lowercase();
    match requested.as_str() {
        "booklet" => settings.mode = PrintMode::Booklet,
        "poster" => settings.mode = PrintMode::Poster,
        "nup" => {
            if let Ok(count) = std::env::var("KITAB_PRINT_NUP").unwrap_or_default().parse() {
                (settings.mode, settings.nup) = (PrintMode::Nup, count);
            }
        }
        _ => {}
    }
    settings
}

fn render_preview(
    plan: &PrintPlan,
    sheet: usize,
    settings: &PrintSettings,
    engine: &dyn DocEngine,
    doc: crate::engine::DocHandle,
    wanted: Wanted,
) -> Result<(image::RgbaImage, u32, u32), String> {
    if !wanted() {
        return Err("Preview was cancelled.".into());
    }
    preview_bitmap(plan, sheet, settings, |page, scale, rotation, roi| {
        let request = RenderRequest {
            page,
            scale,
            rotation,
            tile: Some(TilePx {
                x: roi.x,
                y: roi.y,
                w: roi.w,
                h: roi.h,
            }),
            generation: u64::MAX,
        };
        if !wanted() {
            return Err("Preview was cancelled.".into());
        }
        match engine.render_print_when(doc, request, wanted.clone())? {
            Some(bitmap) if bitmap.width == roi.w && bitmap.height == roi.h => {
                Ok((bitmap.bgra, bitmap.width, bitmap.height))
            }
            Some(_) => Err("The page came back the wrong size.".to_string()),
            None => Err("The page did not draw.".to_string()),
        }
    })
}

fn preview_bitmap(
    plan: &PrintPlan,
    sheet: usize,
    settings: &PrintSettings,
    render: impl FnMut(u32, f32, u16, PixelRect) -> Result<(Vec<u8>, u32, u32), String>,
) -> Result<(image::RgbaImage, u32, u32), String> {
    let (_, height) = raster::sheet_pixels(plan, PREVIEW_DPI)?;
    let (pixels, width, height) =
        raster::render_band(plan, sheet, settings, PREVIEW_DPI, 0, height, render)?;
    // RenderImage consumes BGRA directly. RgbaImage is only the byte container;
    // swapping red and blue here would swap them again when GPUI displays it.
    image::RgbaImage::from_raw(width, height, pixels)
        .map(|image| (image, width, height))
        .ok_or_else(|| "The preview image was empty.".to_string())
}

/// Kitab's window handle, so the system dialog sits in front of it.
fn owner_of(window: &Window) -> isize {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(RawWindowHandle::Win32(h)) =
            HasWindowHandle::window_handle(window).map(|h| h.as_raw())
        {
            return h.hwnd.get();
        }
    }
    // macOS: the window's content view (the print panel finds its window).
    #[cfg(target_os = "macos")]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(RawWindowHandle::AppKit(h)) =
            HasWindowHandle::window_handle(window).map(|h| h.as_raw())
        {
            return h.ns_view.as_ptr() as isize;
        }
    }
    let _ = window;
    0
}

/// The Markdown in `reader` laid out for paper: the work, to run off the UI
/// thread, that writes kitab-md's print HTML and has MuPDF lay it out on A4.
/// It gives the open layout, its page sizes and the HTML file (both to be
/// let go of when done). `None` when `reader` isn't Markdown.
#[allow(clippy::type_complexity)]
fn md_paper(
    reader: &Entity<Reader>,
    cx: &gpui::App,
) -> Option<
    impl FnOnce(
        &dyn DocEngine,
    ) -> Result<
        (
            crate::engine::DocHandle,
            Vec<kitab_core::SizePt>,
            std::path::PathBuf,
        ),
        String,
    > + Send
    + 'static,
> {
    let doc = reader.read(cx).markdown_doc()?;
    let dir = reader
        .read(cx)
        .path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_default();
    // MuPDF lays out with its own fonts, picked by generic family: a font
    // of the user's own prints in its sans-serif.
    let st = Style::get(cx);
    let body = match st.md_face {
        _ if !st.md_face_is(st.md_face) => "sans-serif",
        crate::settings::MdFace::System => "sans-serif",
        crate::settings::MdFace::Serif => "serif",
        crate::settings::MdFace::Mono => "monospace",
    };
    Some(move |engine: &dyn DocEngine| {
        // kitab-print-*.html: the one HTML the engine opens. Its pictures
        // sit beside it, named after it, and go with it (`drop_paper`).
        let file = kitab_print::temp_pdf().with_extension("html");
        let assets = PaperAssets {
            dir,
            page: file.clone(),
            made: std::cell::Cell::new(0),
        };
        let html = kitab_md::print::to_print_html_with(
            &doc,
            &kitab_md::print::PrintStyle {
                body_font: body,
                mono_font: "monospace",
            },
            &assets,
        );
        if let Err(e) = std::fs::write(&file, html) {
            drop_paper(&file);
            return Err(e.to_string());
        }
        let (handle, _) = match engine.open(&file, None) {
            Ok(o) => o,
            Err(e) => {
                drop_paper(&file);
                return Err(format!("{e:?}"));
            }
        };
        let a4 = kitab_core::BookLayout {
            width: 595.0,
            height: 842.0,
            em: 10.5,
            ..kitab_core::BookLayout::DEFAULT
        };
        match engine.relayout(handle, a4) {
            Ok(info) => Ok((handle, info.page_sizes.clone(), file)),
            Err(e) => {
                engine.close(handle);
                drop_paper(&file);
                Err(e)
            }
        }
    })
}

/// Let go of a paper layout's files: the HTML page and its pictures.
fn drop_paper(page: &std::path::Path) {
    let (Some(dir), Some(stem)) = (page.parent(), page.file_stem()) else {
        return;
    };
    let stem = stem.to_string_lossy();
    if !stem.starts_with("kitab-print-") {
        return;
    }
    if let Ok(list) = std::fs::read_dir(dir) {
        for e in list.flatten() {
            if e.file_name().to_string_lossy().starts_with(stem.as_ref()) {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// The pictures a paper layout shows, written beside its page: Mermaid
/// diagrams drawn as the reader draws them (in Mermaid's own colours, made for white paper)
/// and the document's local pictures. Remote pictures stay blocked, as in
/// the reader.
struct PaperAssets {
    /// The Markdown file's folder (pictures are found from it).
    dir: std::path::PathBuf,
    page: std::path::PathBuf,
    made: std::cell::Cell<u32>,
}

impl PaperAssets {
    /// A new file beside the page, named after it: (path, file name).
    fn next(&self, ext: &str) -> (std::path::PathBuf, String) {
        let n = self.made.get();
        self.made.set(n + 1);
        let stem = self
            .page
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = format!("{stem}-{n}.{ext}");
        (self.page.with_file_name(&name), name)
    }
}

impl kitab_md::print::PrintAssets for PaperAssets {
    fn diagram(&self, src: &str) -> Option<kitab_md::print::PrintPicture> {
        let (mut px, w, h, lw, _) =
            crate::reader::draw_mermaid(src, &mermaid_svg::Theme::default_theme(), 1.0).ok()?;
        // Premultiplied BGRA onto white paper, as RGB.
        let mut rgb = Vec::with_capacity(px.len() / 4 * 3);
        for p in px.as_chunks_mut::<4>().0 {
            let clear = 255 - p[3];
            rgb.extend([
                p[2].saturating_add(clear),
                p[1].saturating_add(clear),
                p[0].saturating_add(clear),
            ]);
        }
        let image = image::RgbImage::from_raw(w, h, rgb)?;
        let (path, name) = self.next("png");
        image.save(&path).ok()?;
        // Its size at 100 %, in points.
        Some((name, Some(lw * 0.75)))
    }

    fn image(&self, src: &str, width: Option<f32>) -> Option<kitab_md::print::PrintPicture> {
        /// Bigger pictures print as their alt text.
        const MAX_BYTES: u64 = 40 << 20;
        let lower = src.to_ascii_lowercase();
        if lower.contains("://") || lower.starts_with("data:") {
            return None;
        }
        let clean = src
            .split(['?', '#'])
            .next()
            .unwrap_or(src)
            .replace("%20", " ");
        let path = self.dir.join(clean);
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        // What MuPDF draws in a page.
        if !matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "gif" | "bmp") {
            return None;
        }
        if std::fs::metadata(&path).ok()?.len() > MAX_BYTES {
            return None;
        }
        let (to, name) = self.next(&ext);
        std::fs::copy(&path, &to).ok()?;
        Some((name, width.map(|w| w * 0.75)))
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later

//! One open document: true-size page sheets in a virtualised list (only visible
//! pages render), zoom modes, rotation, keyboard navigation, the password prompt
//! and the error placeholders (PLAN.md Phase 1, DESIGN.md § Page sheets).

mod book;
mod bookmarks;
mod dock;
mod tiles;
mod tint;
mod turn;
pub(crate) use dock::note_toggle as note_dock_toggle;
pub(crate) use dock::set_menu_open;
mod editor;
mod embedding;
pub use embedding::ReaderHit;
pub use find::FindSession;
mod find;
mod folding;
mod footnote;
mod form;
pub mod kinds;
mod minimap;
mod recover;
pub use bookmarks::BookmarkRow;
pub use dock::TOP_INSET;
pub use info::human_size;
pub use marks_list::{MarkRow, MarkSource};
mod geom;
mod info;
mod layer;
mod link_preview;
mod live;
mod markdown;
mod marks_list;
mod markup;
mod math_view;
mod md_select;

/// A code block's scroll bar thumb being dragged: which block, where the
/// pointer and the scroll were when it was grabbed.
#[derive(Clone, Copy)]
pub(crate) struct HDrag {
    key: u64,
    from_x: f32,
    from_offset: f32,
}

/// A Markdown table's column edge being dragged: which table and column,
/// where the pointer was, and every column's width then (window pixels).
#[derive(Clone)]
pub(crate) struct ColDrag {
    key: u64,
    col: usize,
    from_x: f32,
    from: Vec<f32>,
}
mod mermaid;
pub(crate) use mermaid::draw as draw_mermaid;
mod pages;
mod park;
mod place_sig;
mod pointer;
mod present;
mod raster;
mod scrollbar;
mod select;
mod signatures;
mod speech;
pub mod tools;
pub(crate) use signatures::check_words;
pub(crate) use speech::{load_voices, preview as preview_voice, voices};

use crate::actions::*;
use crate::cache::{PageCache, PageKey, scale_key};
use crate::engine::{DocEngine, DocHandle};
use crate::icons::icon;
use crate::library::Library;
use crate::motion;
use crate::render_trace::RenderTrace;
use crate::settings::{DockAt, PageNav};
use crate::style::Style;
use crate::tooltip::Tip;
use gpui::{
    AnyElement, App, AppContext, Bounds, Context, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, ImageSource, InteractiveElement, IntoElement, KeyDownEvent, ListAlignment,
    ListOffset, ListState, MouseButton, MouseDownEvent, MouseMoveEvent, ParentElement, Pixels,
    Point, Render, RenderImage, ScrollWheelEvent, SharedString, StatefulInteractiveElement, Styled,
    Subscription, Window, canvas, div, img, list, prelude::FluentBuilder, px, svg,
};
use image::{Frame, RgbaImage};
use kitab_core::{
    DocInfo, Locator, OpenError, OutlineItem, ReadingState, RectPt, RenderRequest, SizePt, ZoomMode,
};
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

/// Points to logical pixels at 100 %: 1 pt = 1/72 in, 1 px = 1/96 in.
const PX_PER_PT_AT_100: f32 = 96.0 / 72.0;
/// Gap between page sheets and around them (DESIGN.md: 22 px).
const GAP: f32 = crate::layout::PAGE_GAP;
/// Between the two pages of a spread (Two pages, Book view): none, so they
/// meet at the spine like an open book (GitHub #26).
const SPREAD_GAP: f32 = 0.0;
/// Zoom is a continuous scale. These are only its safety limits, not presets:
/// wheel and pinches multiply the current scale, and buttons glide by a fixed
/// ratio instead of snapping to a table of percentages.
const ZOOM_MIN: f32 = 0.1;
const ZOOM_MAX: f32 = 6.4;
const ZOOM_BUTTON_FACTOR: f32 = 1.25;
/// A wheel notch (or pinch delta) of 200 logical pixels is one e-fold.
fn zoom_factor_for_scroll_pixels(dy: f32) -> f32 {
    (dy / 200.0).exp()
}

fn zoom_scaled(current: f32, factor: f32) -> f32 {
    (current * factor).clamp(ZOOM_MIN, ZOOM_MAX)
}

/// A typed percentage (for example `"125"` or `"87.5"`), as a custom zoom
/// factor. Empty or non-finite input applies nothing; values outside 10–640 %
/// use the nearest supported zoom.
fn zoom_factor_from_percent(text: &str) -> Option<f32> {
    let percent = text
        .trim()
        .parse::<f32>()
        .ok()
        .filter(|p| p.is_finite() && *p > 0.0)?;
    Some((percent / 100.0).clamp(ZOOM_MIN, ZOOM_MAX))
}

/// Exponential interpolation is zoom-invariant: a factor from 100 % to 125 %
/// takes the same time as 200 % to 250 %, and every frame stays inside the
/// requested range. The default step is one 60 Hz frame.
const ZOOM_GLIDE_TAU: f32 = 0.022;
fn zoom_glide_next(current: f32, target: f32, dt: f32) -> (f32, bool) {
    if current <= 0.0 || target <= 0.0 || !current.is_finite() || !target.is_finite() {
        return (target.clamp(ZOOM_MIN, ZOOM_MAX), true);
    }
    let ratio = target / current;
    if (ratio - 1.0).abs() < 0.0015 {
        return (target, true);
    }
    let blend = 1.0 - (-dt.max(0.0) / ZOOM_GLIDE_TAU).exp();
    let next = current * ratio.powf(blend);
    if (next / target - 1.0).abs() < 0.0015 {
        (target, true)
    } else {
        (next.clamp(ZOOM_MIN, ZOOM_MAX), false)
    }
}
/// Rendered pages kept per tab (bytes), at least.
// The floor of the rendered-page cache. It grows to hold visible rows, the
// next row and the previous row, so this only decides how many images further
// away are kept: 32 MB is a few pages at a typical size.
const CACHE_BUDGET: usize = 64 * 1024 * 1024;

/// Experiment knob for the whole-page retention budget. Keeping the previous
/// target level avoids rematerializing dense vector pages on a return zoom;
/// 64 MiB was accepted only after the real-window resource check.
fn cache_budget() -> usize {
    static BYTES: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("KITAB_PDF_PAGE_CACHE_MB")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .map(|mb| mb.clamp(8, 512) * 1024 * 1024)
            .unwrap_or(CACHE_BUDGET)
    })
}
/// A page with nothing to show yet first gets a quick render at this share of
/// its sharp scale, so fast scrolling shows the page (soft) instead of paper.
const PREVIEW_SCALE: f32 = 0.25;
/// Pages kept wanted either side of the visible ones; queued renders further
/// away are skipped when their turn comes.
const WANTED_MARGIN: u32 = 2;

/// Renderers round each output axis independently (some use ceil). Budget
/// those integer extents, not the fractional area: even a few missing bytes
/// make two neighbouring pages evict one another on every completion.
fn page_image_bytes(width: f32, height: f32, scale: f32) -> usize {
    let width = (width * scale).ceil().max(0.0) as usize;
    let height = (height * scale).ceil().max(0.0) as usize;
    width.saturating_mul(height).saturating_mul(4)
}

/// A laid-out row and the full-resolution images it needs (device bytes).
struct CacheRow {
    first: usize,
    last: usize,
    height: f32,
    bytes: usize,
}

/// Keep every visible row, one row ahead and the row just left. `offset`
/// includes the hidden part of the first row, in logical pixels. Counting
/// actual rows also handles Book's single cover followed by paired pages.
fn page_cache_window(
    offset: f32,
    viewport: f32,
    previous_bytes: usize,
    rows: impl IntoIterator<Item = CacheRow>,
) -> (u64, u64, usize) {
    let target = offset.max(0.0) + viewport.max(0.0);
    let mut covered = 0.0;
    let mut lo = None;
    let mut hi = 0;
    let mut bytes = previous_bytes;
    let mut ahead = false;
    for row in rows {
        lo.get_or_insert(row.first as u64);
        hi = row.last as u64;
        bytes = bytes.saturating_add(row.bytes);
        if ahead {
            break;
        }
        covered += row.height.max(1.0);
        ahead = covered >= target;
    }
    (lo.unwrap_or(0), hi, bytes)
}

#[cfg(test)]
mod cache_window_tests {
    use super::{CacheRow, page_cache_window, page_image_bytes};

    #[test]
    fn fractional_page_sizes_keep_visible_and_prefetched_images_resident() {
        use crate::cache::{PageCache, PageKey, scale_key};
        use gpui::RenderImage;
        use image::{Frame, RgbaImage};
        use std::sync::Arc;

        // A fit-width cover and its taller neighbour, both over the 32 MiB
        // floor together. Fractional area used to under-budget by 10,000 bytes.
        let sizes = [(2107.6_f32, 3081.6_f32), (2107.6, 3188.6)];
        let (_, _, need) = page_cache_window(
            0.0,
            1000.0,
            0,
            sizes
                .into_iter()
                .enumerate()
                .map(|(p, (w, h))| row(p, p, h, page_image_bytes(w, h, 1.0))),
        );
        let mut cache = PageCache::new(need.max(super::CACHE_BUDGET));
        let key = |page| PageKey {
            page,
            scale_key: scale_key(1.0),
            rotation: 0,
        };
        let old_need: usize = sizes.iter().map(|(w, h)| (w * h * 4.0) as usize).sum();
        // Pin the historical 32 MiB floor here: this fixture reproduces the
        // old eviction independently of the current retention budget.
        let mut old_cache = PageCache::new(old_need.max(32 * 1024 * 1024));
        for (p, (w, h)) in sizes.into_iter().enumerate() {
            let image = Arc::new(RenderImage::new([Frame::new(RgbaImage::new(1, 1))]));
            let bytes = (w.round() as usize) * (h.round() as usize) * 4;
            old_cache.insert(key(p as u32), image.clone(), bytes);
            cache.insert(key(p as u32), image, bytes);
        }
        assert!(
            !old_cache.contains(&key(0)),
            "fixture must reproduce the old eviction"
        );
        for _ in 0..100 {
            assert!(
                cache.get(&key(0)).is_some(),
                "cover was evicted by its neighbour"
            );
            assert!(cache.contains(&key(1)), "prefetched neighbour was evicted");
        }
        assert!(cache.take_evicted().is_empty());
    }

    #[test]
    fn page_budget_covers_independently_rounded_axes() {
        for scale in [0.35, 1.0, 1.5, 4.617] {
            let (w, h) = (456.61_f32 * scale, 667.47_f32 * scale);
            let budget = page_image_bytes(456.61, 667.47, scale);
            for axis in [f32::round, f32::ceil] {
                assert!(budget >= (axis(w) as usize) * (axis(h) as usize) * 4);
            }
        }
        assert_eq!(page_image_bytes(100.0, 200.0, 1.5), 150 * 300 * 4);
        assert_eq!(page_image_bytes(f32::MAX, f32::MAX, 2.0), usize::MAX);
    }

    fn row(first: usize, last: usize, height: f32, bytes: usize) -> CacheRow {
        CacheRow {
            first,
            last,
            height,
            bytes,
        }
    }

    #[test]
    fn single_pages_keep_visible_ahead_and_previous_images() {
        let rows = [
            row(2, 2, 100.0, 10),
            row(3, 3, 100.0, 20),
            row(4, 4, 100.0, 30),
        ];
        assert_eq!(page_cache_window(75.0, 50.0, 5, rows), (2, 4, 65));
    }

    #[test]
    fn two_page_rows_include_both_partners() {
        let rows = [
            row(0, 1, 100.0, 30),
            row(2, 3, 100.0, 70),
            row(4, 5, 100.0, 110),
        ];
        assert_eq!(page_cache_window(0.0, 100.0, 0, rows), (0, 3, 100));
    }

    #[test]
    fn book_cover_does_not_undercount_the_following_spread() {
        let rows = [
            row(0, 0, 80.0, 10),
            row(1, 2, 100.0, 50),
            row(3, 4, 100.0, 90),
        ];
        assert_eq!(page_cache_window(0.0, 120.0, 0, rows), (0, 4, 150));
    }

    #[test]
    fn mixed_row_heights_and_sizes_do_not_use_the_first_row_as_a_template() {
        let rows = [
            row(2, 3, 200.0, 100),
            row(4, 5, 25.0, 20),
            row(6, 7, 30.0, 40),
            row(8, 8, 80.0, 15),
        ];
        assert_eq!(page_cache_window(190.0, 60.0, 7, rows), (2, 8, 182));
    }

    #[test]
    fn final_unpaired_page_and_empty_documents_stay_in_bounds() {
        assert_eq!(
            page_cache_window(5.0, 500.0, 30, [row(4, 4, 100.0, 10)]),
            (4, 4, 40)
        );
        assert_eq!(page_cache_window(0.0, 500.0, 0, []), (0, 0, 0));
    }
}

/// Run a zoom transition only when it can change the mode. Keep anchor sampling
/// and list reset inside `apply`: even an equal layout signature can reset
/// measured rows and cancel the tiles still wanted on screen.
fn apply_zoom_change(
    current: ZoomMode,
    requested: ZoomMode,
    idempotent: bool,
    apply: impl FnOnce(),
) {
    if idempotent && current == requested {
        return;
    }
    apply();
}

/// Same executable, separate process environments for the window A/B.
fn pdf_zoom_idempotent_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| std::env::var("KITAB_PDF_ZOOM_IDEMPOTENT").as_deref() != Ok("0"))
}

/// A page point held at the pointer (or viewport centre) throughout a zoom burst.
/// Both immediate and post-layout positioning use this single anchor.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ZoomAnchor {
    page: usize,
    point_pt: f32,
    x_pt: f32,
    across: f32,
    down: f32,
    viewport: (f32, f32),
}

#[cfg(test)]
mod zoom_idempotent_tests {
    use super::{ZoomAnchor, ZoomMode, apply_zoom_change};
    use gpui::{ListAlignment, ListOffset, ListState, px};
    use std::time::Instant;

    #[test]
    fn repeated_mode_preserves_anchor_clock_and_list_layout() {
        for mode in [
            ZoomMode::FitWidth,
            ZoomMode::FitPage,
            ZoomMode::ActualSize,
            ZoomMode::Custom(0.1),
            ZoomMode::Custom(6.4),
        ] {
            // A pending burst anchor and a nonzero list position expose both
            // resampling the pointer and resetting the list, even when scale
            // and generation would otherwise stay the same (D93).
            let list = ListState::new(40, ListAlignment::Top, px(800.0));
            let top = ListOffset {
                item_ix: 12,
                offset_in_item: px(137.0),
            };
            list.scroll_to(top);
            let anchor = ZoomAnchor {
                page: 12,
                point_pt: 321.0,
                x_pt: 98.0,
                across: -24.0,
                down: 405.0,
                viewport: (1000.0, 800.0),
            };
            let mut pending_anchor = Some(anchor);
            let clock = Instant::now();
            let mut zoom_at = Some(clock);
            let mut layout_sig = Some((8533_i64, 90_u16));
            let mut generation = 7_u64;
            let mut saves = 0;
            for _ in 0..6 {
                apply_zoom_change(mode, mode, true, || {
                    pending_anchor = None;
                    zoom_at = None;
                    list.reset(40);
                    layout_sig = None;
                    generation += 1;
                    saves += 1;
                });
            }
            assert_eq!(pending_anchor, Some(anchor));
            assert_eq!(zoom_at, Some(clock));
            assert_eq!(list.logical_scroll_top().item_ix, top.item_ix);
            assert_eq!(list.logical_scroll_top().offset_in_item, top.offset_in_item);
            assert_eq!(layout_sig, Some((8533, 90)));
            assert_eq!(generation, 7);
            assert_eq!(saves, 0);
        }
    }

    #[test]
    fn different_modes_apply_even_when_their_numeric_scale_matches() {
        let modes = [
            ZoomMode::FitWidth,
            ZoomMode::FitPage,
            ZoomMode::ActualSize,
            ZoomMode::Custom(1.0),
            ZoomMode::Custom(6.4),
        ];
        // FitWidth and FitPage may both resolve to 100%, as does ActualSize.
        // All pairs still need the full transition; comparing only px_per_pt
        // would incorrectly leave a fit mode attached to future viewport sizes.
        for current in modes {
            for requested in modes {
                if current == requested {
                    continue;
                }
                let mut mode = current;
                let mut applied = 0;
                apply_zoom_change(current, requested, true, || {
                    mode = requested;
                    applied += 1;
                });
                assert_eq!(mode, requested);
                assert_eq!(applied, 1, "{current:?} -> {requested:?}");
            }
        }
    }

    #[test]
    fn disabled_gate_keeps_the_legacy_same_mode_transition() {
        // The environment switch and non-PDF readers both pass false.
        let list = ListState::new(40, ListAlignment::Top, px(800.0));
        list.scroll_to(ListOffset {
            item_ix: 12,
            offset_in_item: px(137.0),
        });
        let mut applied = 0;
        apply_zoom_change(ZoomMode::Custom(6.4), ZoomMode::Custom(6.4), false, || {
            list.reset(40);
            applied += 1;
        });
        assert_eq!(applied, 1);
        assert_eq!(list.logical_scroll_top().item_ix, 0);
        assert_eq!(list.logical_scroll_top().offset_in_item, px(0.0));
    }
}

#[cfg(test)]
mod continuous_zoom_tests {
    use super::{
        ZOOM_BUTTON_FACTOR, ZOOM_MAX, ZOOM_MIN, zoom_factor_for_scroll_pixels,
        zoom_factor_from_percent, zoom_glide_next, zoom_scaled,
    };

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1.0e-5 * a.abs().max(b.abs()).max(1.0)
    }

    #[test]
    fn wheel_and_button_factors_are_arbitrary_multipliers() {
        let notch = zoom_factor_for_scroll_pixels(20.0);
        assert!(notch > 1.10 && notch < 1.11, "one 20-pixel notch: {notch}");
        assert!(close(zoom_factor_for_scroll_pixels(40.0), notch * notch));
        assert!(close(zoom_factor_for_scroll_pixels(-20.0), 1.0 / notch));
        let a = zoom_scaled(1.0, notch);
        let b = zoom_scaled(a, ZOOM_BUTTON_FACTOR);
        assert!(a > 1.0 && a < 1.12 && b > 1.2 && b < 1.5);
        assert_ne!(zoom_scaled(a, notch), a);
        assert_eq!(zoom_scaled(1.0, 1000.0), ZOOM_MAX);
        assert_eq!(zoom_scaled(1.0, 0.0001), ZOOM_MIN);
    }

    #[test]
    fn a_typed_zoom_percentage_is_parsed_and_bounded() {
        assert_eq!(zoom_factor_from_percent("125"), Some(1.25));
        assert_eq!(zoom_factor_from_percent("  87.5 "), Some(0.875));
        assert_eq!(zoom_factor_from_percent("20.0"), Some(0.2));
        assert_eq!(zoom_factor_from_percent("640"), Some(ZOOM_MAX));
        // Positive out-of-range values select the nearest supported zoom
        // rather than failing silently.
        assert_eq!(zoom_factor_from_percent("5"), Some(ZOOM_MIN));
        assert_eq!(zoom_factor_from_percent("9999"), Some(ZOOM_MAX));
        for invalid in [
            "", "  ", "NaN", "infinity", "-1", "0", "abc", "12abc", "100%",
        ] {
            assert_eq!(zoom_factor_from_percent(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn glide_is_monotonic_and_lands_on_the_target_at_any_frame_rate() {
        for target in [1.25_f32, 1.105, 0.8, 0.1] {
            let mut current = 1.0_f32;
            let mut frames = 0;
            while frames < 60 {
                let (next, done) = zoom_glide_next(current, target, 1.0 / 60.0);
                if target > current {
                    assert!(next >= current && next <= target);
                } else {
                    assert!(next <= current && next >= target);
                }
                current = next;
                frames += 1;
                if done {
                    break;
                }
            }
            assert_eq!(current, target, "{target}");
            assert!(frames <= 10, "a short transition: {frames} frames");
        }
        let (mut slow, mut fast) = (1.0_f32, 1.0_f32);
        for _ in 0..6 {
            slow = zoom_glide_next(slow, 1.3, 1.0 / 60.0).0;
        }
        for _ in 0..12 {
            fast = zoom_glide_next(fast, 1.3, 1.0 / 120.0).0;
        }
        assert!(close(slow, fast), "{slow} vs {fast}");
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Opening,
    NeedsPassword { wrong: bool },
    Failed(OpenError),
    Open,
}

/// Events the shell listens to (tab title, outline).
pub enum ReaderEvent {
    /// User intent, sent before scrolling or changing the reading destination.
    /// Host-driven restore/jump methods do not emit this event.
    UserNavigation {
        reading: bool,
    },
    /// An ordinary printed-page click handed to an embedded host for source sync.
    SourceClick {
        point: Point<Pixels>,
    },
    /// A Markdown file link, retaining its optional anchor for the destination.
    OpenLink {
        path: PathBuf,
        fragment: Option<String>,
    },
    Opened,
    /// The page scrolled, or a link's card opened: the workspace's Look up
    /// card closes (only one floating card at a time).
    CloseLookup,
    PageChanged,
    /// Right click on the page area, at this window position.
    ContextMenu(Point<Pixels>),
    /// The dock's ⋯ button, at this window position.
    MoreMenu(Point<Pixels>),
    /// Markdown's typography panel (typeface and text size), at the dock's button.
    TypeMenu(Point<Pixels>),
    /// Read aloud's panel (controls, speed, tone, voice), at the dock's speaker.
    SpeechMenu(Point<Pixels>),
    /// The "can't open" screen's buttons: close this tab, take the file off
    /// Home, or find where it went.
    CloseMe,
    Forget,
    Locate,
    /// A link in a Markdown document points at another file: open it in a tab.
    OpenPath(PathBuf),
    /// Zoom in a book changed the text size (points), for every book.
    BookText(f32),
    /// Presentation mode started or ended (the workspace goes full screen).
    Presenting(bool),
    /// The dock's Print button.
    Print,
    /// A text or data file's text size, a step bigger (1) or smaller (-1):
    /// Ctrl+wheel, Ctrl+= and Ctrl+-. Kept for all such files.
    TextSize(f32),
    /// The dock's hide arrow, or its handle while hidden. Sent to the
    /// workspace directly: dispatched as an action from the focus, it was
    /// lost when the editor of a data file had it.
    ToggleDock,
    /// The dock's Password button.
    Password,
    /// The signatures were verified (or verified again).
    Signatures,
    /// Out of sight, it let go of rendered pages: the workspace frees
    /// their GPU memory (`Reader::take_released`).
    Released,
    /// The status bar's signature badge: show the Signatures pane.
    ShowSignatures,
    /// Sign…: the page and box (page points from the top-left) the user
    /// clicked, or `None` when placing was cancelled.
    SignaturePlaced(Option<(u32, [f32; 4])>),
    /// Something went wrong that the reader should hear about (a toast).
    Message(String),
    /// Something to know, not an error (a toast that goes by).
    Note(String),
    /// Asked to go on with the end of the document in view: the workspace
    /// offers the next book in the folder (GitHub #9).
    PastEnd,
}

/// What "Save page as…" writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageExport {
    Image,
    Text,
    Pdf,
}

impl PageExport {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Image => "png",
            Self::Text => "txt",
            Self::Pdf => "pdf",
        }
    }
}

/// Resolution of pages copied or saved as images.
pub const EXPORT_DPI: f32 = 150.0;

/// How many pages across (View › Single page / Two pages / Book view).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Spread {
    #[default]
    Single,
    /// Pages side by side in pairs: 1-2, 3-4…
    Two,
    /// The first page (the cover) alone, then pairs: 2-3, 4-5…, as a
    /// printed book opens.
    Book,
}

/// Jumps remembered for Alt+Left / Alt+Right.
const HISTORY_MAX: usize = 100;

impl EventEmitter<ReaderEvent> for Reader {}

/// Earliest outstanding redraw; superseded callbacks cannot consume its slot.
#[derive(Default)]
struct RenderWake {
    pending: Option<(std::time::Instant, u64)>,
    serial: u64,
}

impl RenderWake {
    fn arm(&mut self, now: std::time::Instant, delay: Duration) -> Option<u64> {
        let deadline = now + delay;
        if self.pending.is_some_and(|(at, _)| at <= deadline) {
            return None;
        }
        self.serial = self.serial.wrapping_add(1);
        self.pending = Some((deadline, self.serial));
        Some(self.serial)
    }

    fn fired(&mut self, token: u64) -> bool {
        if !self.pending.is_some_and(|(_, current)| current == token) {
            return false;
        }
        self.pending = None;
        true
    }
}

/// Failed whole-page requests keep a cooldown even if another redraw arrives.
/// Time is supplied by the caller so retry/wake ordering can be tested directly.
#[derive(Default)]
struct RenderRetries {
    generation: Option<u64>,
    entries: std::collections::HashMap<PageKey, (std::time::Instant, Duration)>,
}

impl RenderRetries {
    fn generation(&mut self, generation: u64) {
        if self.generation != Some(generation) {
            self.entries.clear();
            self.generation = Some(generation);
        }
    }

    fn remaining(
        &mut self,
        generation: u64,
        key: &PageKey,
        now: std::time::Instant,
    ) -> Option<Duration> {
        self.generation(generation);
        self.entries
            .get(key)
            .and_then(|(at, _)| at.checked_duration_since(now))
            .filter(|d| !d.is_zero())
    }

    fn failed(
        &mut self,
        generation: u64,
        key: PageKey,
        now: std::time::Instant,
        wanted: bool,
    ) -> Option<Duration> {
        self.generation(generation);
        if !wanted {
            self.entries.remove(&key);
            return None;
        }
        let delay = self
            .entries
            .get(&key)
            .map_or(Duration::from_millis(50), |(_, d)| {
                (*d * 2).min(Duration::from_secs(1))
            });
        self.entries.insert(key, (now + delay, delay));
        Some(delay)
    }
}

/// Tracks whether this tab's open belongs in Recent. A new tab marks on its
/// first successful load. A restored tab waits until the user turns to it;
/// activation while it is still loading is recorded once the load completes.
#[derive(Clone, Copy, Default)]
struct OpenMark {
    /// Recent was already told, or the user has asked for this tab to be marked.
    counted: bool,
    /// A successful load should put the document at the top of Recent.
    on_open: bool,
}

impl OpenMark {
    fn new(fresh: bool) -> Self {
        Self {
            counted: false,
            on_open: fresh,
        }
    }

    /// Whether the load starting now should record a fresh open.
    fn opening(&self) -> bool {
        self.on_open
    }

    /// The user turned to the tab. Returns true when Recent can be marked
    /// immediately; while the document is still loading, mark after it opens.
    fn activate(&mut self, is_open: bool) -> bool {
        if self.counted {
            return false;
        }
        self.counted = true;
        if is_open {
            true
        } else {
            self.on_open = true;
            false
        }
    }

    /// A load finished. `marked` says whether its library call already put the
    /// file in Recent. Returns whether a later activation still needs marking
    /// now that the library knows the document.
    fn opened(&mut self, marked: bool) -> bool {
        if marked {
            self.counted = true;
        }
        let late_mark = self.on_open && !marked;
        self.on_open = false;
        late_mark
    }
}

pub struct Reader {
    /// Host embedding policy; retained through artifact reopen/reload.
    read_only: bool,
    pub path: PathBuf,
    engine: Arc<dyn DocEngine>,
    library: Arc<dyn Library>,
    doc: Option<DocHandle>,
    pub info: Option<DocInfo>,
    pub status: Status,
    zoom: ZoomMode,
    rotation: u16,
    list: ListState,
    cache: PageCache,
    turn: Rc<std::cell::RefCell<turn::TurnFrame>>,
    /// Pages painted from pixels in memory during the last frame: their
    /// textures are on the GPU now, so the copies in memory can go.
    painted: Rc<std::cell::RefCell<Vec<PageKey>>>,
    /// `gpui::kitab_image_misses` when this tab last looked.
    seen_misses: usize,
    pending: crate::render_schedule::Pending<PageKey>,
    generation: u64,
    focus: FocusHandle,
    password: String,
    viewport: (f32, f32),
    last_page: usize,
    /// A save is scheduled (debounced: at most one write per 2 s).
    save_scheduled: bool,
    /// The tab has closed: its document is handed back and never reopened.
    pub(crate) closing: bool,
    /// Whether this tab's open belongs in Recent. Restored tabs wait until
    /// the user turns to them; disk reloads never count as a new open.
    recent_mark: OpenMark,
    /// The page colour the cached pages were drawn in.
    drawn_tint: Option<tint::Tint>,
    /// Deep zoom's sharp tiles over pages too large to draw whole.
    tiles: tiles::Tiles,
    /// One page across, two, or two after a cover alone (Ctrl+6/7/8).
    spread: Spread,
    /// Pages run right to left (the second of a pair goes on the left);
    /// noted each frame for the geometry, which has no `App`.
    spread_rtl: bool,
    /// Where to go once the first layout has a viewport (restored reading state).
    restore: Option<ReadingState>,
    /// One pad-aware page-point anchor for pointer, centre and markup jumps.
    /// Reapplied after layout and reused through a rapid zoom burst.
    pending_anchor: Option<ZoomAnchor>,
    /// When the last zoom step was applied. A burst of Ctrl+wheel steps keeps one
    /// anchor so the page point under the viewport does not drift between them.
    zoom_at: Option<std::time::Instant>,
    /// The page field (Ctrl+G or a click on the page number).
    page_focus: FocusHandle,
    /// The password prompt's field; focused when the prompt appears.
    password_focus: FocusHandle,
    focus_password: bool,
    /// The field's text while it is being edited.
    page_edit: Option<String>,
    /// The zoom percentage field in the page navigator while it is edited.
    zoom_edit: Option<String>,
    /// The first typed digit replaces the current percentage.
    zoom_edit_fresh: bool,
    zoom_focus: FocusHandle,
    /// The scrubber track's bounds from the last frame, for clicks and drags.
    track: Rc<Cell<Option<Bounds<Pixels>>>>,
    dragging: bool,
    /// The scroll bar's bounds from the last frame.
    bar: Rc<Cell<Option<Bounds<Pixels>>>>,
    /// Dragging the scroll bar: where the pointer holds the thumb (pixels
    /// from its top).
    bar_grab: Option<f32>,
    scrub: scrollbar::Scrub,
    /// The scroll bar that fades when the pages stop (Settings › Reading).
    bar_fade: scrollbar::BarFade,
    /// The horizontal scroll bar's bounds and grab point.
    hbar: Rc<Cell<Option<Bounds<Pixels>>>>,
    hbar_grab: Option<f32>,
    /// How far the pages are moved sideways, in pixels (more shows more of
    /// their right side), when zoomed wider than the window (issue #14).
    /// Each row keeps it within its own overhang, so a narrower page stays
    /// centred.
    pan_x: f32,
    /// The hand tool (the dock's hand, or Ctrl+K): dragging moves the page
    /// instead of selecting text.
    hand: bool,
    /// Space is held: the hand works until it's let go. `true` once it was
    /// used, so letting go doesn't also move down a screen.
    space_hand: Option<bool>,
    /// Dragging with the hand: where the pointer was last.
    hand_drag: Option<Point<Pixels>>,
    /// Middle-click scrolling, and which run of it is current.
    autoscroll: Option<crate::autoscroll::AutoScroll>,
    back: Vec<usize>,
    forward: Vec<usize>,
    _subs: Vec<Subscription>,
    /// First and last page on screen last frame (packed hi << 32 | lo), read by
    /// render workers to skip pages that scrolled away.
    visible: Arc<std::sync::atomic::AtomicU64>,
    /// `KITAB_TRACE_RENDER=1`: log render times and blank pages to stderr.
    trace: bool,
    blank_since: std::collections::HashMap<u32, std::time::Instant>,
    /// Average render time (ms) of quick previews and of sharp pages. On
    /// scanned books decoding the page image dominates and a preview is no
    /// faster, so previews stop once that shows.
    quick_ms: Option<f32>,
    sharp_ms: Option<f32>,
    /// +1 scrolling down, -1 up: which neighbour to render ahead.
    scroll_dir: i8,
    last_top: usize,
    /// The reader has scrolled since opening: from then on the next page is
    /// rendered ahead. Opening renders only what shows (memory, CPU).
    scrolled: bool,
    /// Smooth scrolling under way: how far is left to go.
    glide: Option<Glide>,
    /// The glide's next step is booked (`glide_next_frame`).
    glide_tick: bool,
    /// A pinch is under way until then: pages stretch to the new size and
    /// are drawn sharp once it settles, not at every step of the pinch. The
    /// same hold keeps a smooth wheel/button glide from redrawing mid-flight.
    zoom_gesture_until: Option<std::time::Instant>,
    zoom_gesture_serial: u64,
    /// Visible sharp demand is released as soon as the glide reaches its
    /// target; speculative neighbour pages wait a short handoff so they do
    /// not compete with the first visible tiles (the D107 settle ordering).
    zoom_prefetch_until: Option<std::time::Instant>,
    /// A wheel notch or a button zoom eases towards a multiplicative target;
    /// further input during the glide lengthens the same target.
    zoom_glide: Option<ZoomGlide>,
    zoom_glide_serial: u64,
    /// Settings › Reading › Infinite zoom, last seen in a frame.
    infinite_zoom: bool,
    /// When the scale last changed (pinch, Ctrl+wheel, a zoom step).
    zoomed_at: Option<std::time::Instant>,
    /// Each page's last sharp render cost, milliseconds per megapixel: a page
    /// that is slow at the zoom in hand waits out a run of zoom steps.
    page_ms: std::collections::HashMap<u32, f32>,
    /// Earliest redraw for zoom settling or a render retry.
    settle_wake: RenderWake,
    render_retries: RenderRetries,
    /// Unsaved work from a crash, put back once the document has opened.
    pending_recovery: Option<crate::recovery::Unsaved>,
    last_frame: Option<std::time::Instant>,
    /// The password that opened this document, if it needed one (memory only).
    unlock: Option<String>,
    find: find::FindState,
    layers: layer::Layers,
    select: select::SelectState,
    /// Text selection in Markdown (md_select.rs).
    md_sel: md_select::MdSelect,
    /// A code block's sideways scroll bar being dragged.
    md_hdrag: Option<HDrag>,
    /// A Markdown table's column edge being dragged.
    md_coldrag: Option<ColDrag>,
    /// Markdown's text scale when the file has no zoom of its own
    /// (Settings › Reading › Markdown text size); followed each frame.
    md_base: f32,
    /// The text-contrast curve the pages in the cache were drawn with
    /// (Settings › Reading › Text contrast, D31); a change drops them.
    text_gamma: f32,
    text_gain: f32,
    image_render: kitab_core::ImageRenderSettings,
    dock: dock::DockState,
    /// Room kept free above the first page (sidebar tabs: the window buttons).
    top_inset: f32,
    /// A Markdown document: its blocks are the list's items instead of pages.
    md: Option<markdown::MdState>,
    /// A text file showing as a book is to open in the editor instead, this
    /// far through (0 to 1): where it was being read.
    as_text: Option<f32>,
    /// Ctrl+wheel's movement not yet a whole text-size step (data files).
    text_zoom_acc: f32,
    /// A book's layout (EPUB, MOBI, FB2, TXT); `None` for files with pages.
    book: Option<book::BookState>,
    /// Drawing and markup on the pages.
    markup: markup::MarkupState,
    /// The PDF's form, as it is being filled in.
    form: form::FormState,
    /// The file's size in bytes, for the info chip (read off the UI thread).
    file_size: Option<u64>,
    /// The PDF's signatures, verified off the UI thread after opening.
    signatures: Option<Vec<kitab_core::SignatureCheck>>,
    /// Sign…: the next click on a page places the signature.
    placing: bool,
    /// A page to show once the document is laid out (a library search hit).
    pending_page: Option<u32>,
    /// The book style the document was opened in.
    opened_style: kitab_core::BookStyle,
    /// The anchor page's scale (×1000) and rotation at the last relayout:
    /// when they haven't changed, renders in flight are still right.
    layout_sig: Option<(i64, u16)>,
    /// The annotations already in the file, once the Marks panel asked.
    file_annots: Option<Vec<kitab_core::FileAnnot>>,
    /// Bookmarked pages (Ctrl+D), in page order.
    bookmark_rows: Vec<bookmarks::BookmarkRow>,
    /// The sidebar's Pages pane (thumbnails).
    pages: pages::PagesState,
    /// Presentation mode (F5), when on.
    present: Option<present::Present>,
    /// Start presenting once open (`present_when_open`).
    present_pending: bool,
    /// This is the tab showing (Markdown live reload looks at its file).
    watched: bool,
    /// The open fixed PDF was read from an in-memory snapshot, so changing
    /// that setting for the showing tab can release or reacquire its file.
    open_unlocked: bool,
    /// A footnote shown beside its mark.
    note: Option<footnote::NotePop>,
    /// A right-clicked link's destination, shown without going (#36).
    link_preview: Option<link_preview::LinkPreview>,
    /// Back, floating for a while after a link jumped away.
    back_hint: Option<link_preview::BackHint>,
    preview_serial: u64,
    /// Previews' pictures let go of: their GPU memory is freed next frame.
    preview_released: Vec<Arc<RenderImage>>,
    /// The link under the pointer (page, link), for Ctrl+hover.
    hover_link: Option<(usize, kitab_core::Link)>,
    /// Bumped by any key, wheel or other modifier: a Ctrl peek waiting to
    /// open checks it hasn't changed (`link_preview::arm_peek`).
    peek_serial: u64,
    /// Bumped when form fields or annotations to take out change: with the
    /// editor's own count, it tells crash recovery whether to look again.
    work_serial: u64,
    /// This frame's settings, taken once as it starts: each page and
    /// Markdown block drawn in it shares them rather than copying them all
    /// (a dozen strings and two themes) for itself.
    frame_style: Option<std::rc::Rc<Style>>,
    /// The link a Ctrl peek is waiting to open (its page and place).
    peek_armed: Option<(usize, kitab_core::RectPt)>,
    /// Bumped to end a live-reload loop.
    watch_gen: u64,
    /// Out of sight (another tab shows): it keeps only what it showed, and
    /// renders still arriving are let go (see `park`).
    parked: bool,
    /// Smaller stand-ins of its pages are being made (`park`).
    shrinking: bool,
    /// The window's scale factor at the last frame.
    scale_factor: f32,
    /// Read aloud.
    speech: speech::SpeechState,
}

/// Smooth scrolling under way.
struct Glide {
    /// Pixels still to scroll (down is positive).
    left: f32,
    /// When the last step was taken; `None` until the first.
    at: Option<std::time::Instant>,
}

/// A short, pointer-anchored zoom transition. The anchor is sampled once so
/// every frame keeps the same page point under the pointer while the list is
/// repeatedly re-measured; a new notch only moves the shared target.
struct ZoomGlide {
    /// Absolute multiplier (1.0 = 100 %).
    target: f32,
    anchor: ZoomAnchor,
    last: Option<std::time::Instant>,
}

/// The screen's frame period, learned from the glide's own frames (GPUI
/// doesn't say what it is on Windows), so each step covers whole frames
/// of it rather than the time since the last frame was built. That time
/// wanders a millisecond or two either side of the screen's beat while the
/// frames are shown on it, so steps of it made the motion shake (most
/// visible on text). A first step is one frame: it used to count one
/// 60 Hz frame, and on a faster screen jumped three times too far.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GlidePace {
    /// Seconds.
    period: f32,
    /// The last few frame intervals (seconds), oldest first: the period is
    /// their median, so it settles within a frame or two and a frame built
    /// early or late doesn't move it.
    recent: [f32; GlidePace::KEEP],
    n: usize,
}

impl Default for GlidePace {
    fn default() -> Self {
        GlidePace {
            period: 1.0 / 60.0,
            recent: [0.0; GlidePace::KEEP],
            n: 0,
        }
    }
}

/// What every tab's glide and middle-click scrolling have learned.
static GLIDE_PACE: std::sync::Mutex<Option<GlidePace>> = std::sync::Mutex::new(None);

impl GlidePace {
    const KEEP: usize = 9;

    /// What the tabs have learned so far.
    pub(crate) fn shared() -> Self {
        GLIDE_PACE.lock().ok().and_then(|g| *g).unwrap_or_default()
    }

    pub(crate) fn share(self) {
        if let Ok(mut g) = GLIDE_PACE.lock() {
            *g = Some(self);
        }
    }

    /// The time a step covers when `raw` seconds have gone by since the last
    /// one (`None`: the first step).
    pub(crate) fn step_time(&mut self, raw: Option<f32>) -> f32 {
        let Some(raw) = raw.filter(|r| (0.002..0.1).contains(r)) else {
            return self.period;
        };
        // A frame or more went by: one frame's share of it is a sample.
        let frames = (raw / self.period).round().max(1.0);
        if self.n == Self::KEEP {
            self.recent.copy_within(1.., 0);
            self.n -= 1;
        }
        self.recent[self.n] = raw / frames;
        self.n += 1;
        let mut sorted = self.recent;
        let sorted = &mut sorted[..self.n];
        sorted.sort_by(f32::total_cmp);
        self.period = sorted[self.n / 2].clamp(1.0 / 360.0, 1.0 / 24.0);
        ((raw / self.period).round().max(1.0) * self.period).min(0.05)
    }
}

/// A pinch counts as over when the fingers have been still this long.
/// Renders a pinch makes stale stop part-way (kitab-mupdf `abort.rs`), so
/// this can be short: a page that draws fast is sharp soon after.
const PINCH_SETTLE: Duration = Duration::from_millis(60);
/// A page whose sharp render costs this long or more **at the zoom in hand**
/// (milliseconds per megapixel × megapixels, see [`Reader::page_ms`]) is "slow"
/// (a scan, a map): after a zoom it keeps its stretched picture until zooming
/// has paused for [`SLOW_SETTLE`], and it keeps a small picture so that tiles
/// make it sharp (M02632).
const SLOW_PAGE_MS: f32 = 250.0;
const SLOW_SETTLE: Duration = Duration::from_millis(350);

/// Record a soft page paint, at most a few times a second.
///
/// The trace answers one question directly: after a zoom, does the sharp
/// picture ever arrive? A page painted from a picture smaller than its sheet is
/// soft (the previous scale, stretched), and that shows up here (M02632).
fn mark_soft(detail: &str) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let start = START.get_or_init(std::time::Instant::now);
    let now = start.elapsed().as_millis() as u64;
    if now.saturating_sub(LAST.load(Ordering::Relaxed)) > 400 {
        LAST.store(now, Ordering::Relaxed);
        kitab_os::trace::mark(detail);
    }
}

/// With Glide at 60 frames a second on, smooth scrolling steps this often.
const GLIDE_FRAME: Duration = Duration::from_micros(16_667);

/// Smooth scrolling covers 63 % of what is left in this many seconds.
const GLIDE_TIME: f32 = 0.07;

/// How far one line of a mouse wheel scrolls the pages, in pixels: a notch
/// is usually three lines, so about 100 px, as a web browser scrolls.
const WHEEL_LINE: f32 = 33.0;

/// What a page render is for: the reading view (a quick preview or the sharp
/// page) or a thumbnail in the Pages pane, with its own test for whether it
/// is still wanted.
enum RenderFor {
    Page { quick: bool },
    Prefetch,
    Presentation(crate::engine::Wanted),
    Thumbnail(crate::engine::Wanted),
}

impl Reader {
    pub fn new(
        path: PathBuf,
        engine: Arc<dyn DocEngine>,
        library: Arc<dyn Library>,
        counts: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // Workspace::activate takes focus. Restoring a background reader
        // must leave shortcuts and any focused input on the visible tab.
        let focus = cx.focus_handle();
        let page_focus = cx.focus_handle();
        let zoom_focus = cx.focus_handle();
        // Clicking away from the page field cancels the edit.
        let (find_field, find_sub) = find::new_field(window, cx);
        let blur = cx.on_blur(&page_focus, window, |r, _, cx| {
            r.page_edit = None;
            cx.notify();
        });
        let zoom_blur = cx.on_blur(&zoom_focus, window, |r, _, cx| {
            r.zoom_edit = None;
            r.zoom_edit_fresh = false;
            cx.notify();
        });
        engine.set_image_render_settings(Style::get(cx).image_render);
        let mut this = Self {
            read_only: false,
            path,
            engine,
            library,
            doc: None,
            info: None,
            status: Status::Opening,
            zoom: ZoomMode::FitWidth,
            rotation: 0,
            list: ListState::new(0, ListAlignment::Top, px(800.0)),
            cache: PageCache::new(cache_budget()),
            turn: Rc::default(),
            painted: Rc::default(),
            seen_misses: gpui::kitab_image_misses(),
            pending: Default::default(),
            generation: 1,
            focus,
            password: String::new(),
            viewport: (0.0, 0.0),
            last_page: 0,
            save_scheduled: false,
            closing: false,
            recent_mark: OpenMark::new(counts),
            drawn_tint: None,
            tiles: Default::default(),
            spread: Spread::Single,
            spread_rtl: false,
            restore: None,
            pending_anchor: None,
            zoom_at: None,
            page_focus,
            password_focus: cx.focus_handle(),
            focus_password: false,
            page_edit: None,
            zoom_edit: None,
            zoom_edit_fresh: false,
            zoom_focus,
            track: Rc::new(Cell::new(None)),
            dragging: false,
            bar: Rc::new(Cell::new(None)),
            bar_grab: None,
            scrub: Default::default(),
            bar_fade: Default::default(),
            hbar: Rc::new(Cell::new(None)),
            hbar_grab: None,
            pan_x: 0.0,
            hand: false,
            space_hand: None,
            hand_drag: None,
            autoscroll: None,
            back: Vec::new(),
            forward: Vec::new(),
            _subs: vec![blur, zoom_blur, find_sub],
            visible: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            trace: std::env::var_os("KITAB_TRACE_RENDER").is_some(),
            blank_since: std::collections::HashMap::new(),
            quick_ms: None,
            sharp_ms: None,
            scroll_dir: 1,
            last_top: 0,
            scrolled: false,
            glide: None,
            glide_tick: false,
            zoom_gesture_until: None,
            zoom_gesture_serial: 0,
            zoom_prefetch_until: None,
            zoom_glide: None,
            zoom_glide_serial: 0,
            infinite_zoom: Style::get(cx).infinite_zoom,
            zoomed_at: None,
            page_ms: std::collections::HashMap::new(),
            settle_wake: RenderWake::default(),
            render_retries: RenderRetries::default(),
            pending_recovery: None,
            last_frame: None,
            unlock: None,
            find: find::FindState::new(find_field),
            layers: layer::Layers::default(),
            select: select::SelectState::default(),
            md_sel: md_select::MdSelect::default(),
            md_hdrag: None,
            md_coldrag: None,
            md_base: f32::from(Style::get(cx).md_text) / 100.0,
            text_gamma: Style::get(cx).text_gamma,
            text_gain: Style::get(cx).text_gain,
            image_render: Style::get(cx).image_render,
            dock: dock::DockState::default(),
            top_inset: 0.0,
            md: None,
            as_text: None,
            text_zoom_acc: 0.0,
            book: None,
            markup: markup::MarkupState::default(),
            form: form::FormState::default(),
            file_size: None,
            signatures: None,
            placing: false,
            pending_page: None,
            opened_style: kitab_core::BookStyle::DEFAULT,
            layout_sig: None,
            file_annots: None,
            bookmark_rows: Vec::new(),
            pages: pages::PagesState::default(),
            present: None,
            present_pending: false,
            watched: false,
            open_unlocked: false,
            note: None,
            link_preview: None,
            back_hint: None,
            preview_serial: 0,
            preview_released: Vec::new(),
            hover_link: None,
            peek_serial: 0,
            work_serial: 0,
            frame_style: None,
            peek_armed: None,
            watch_gen: 0,
            parked: false,
            shrinking: false,
            scale_factor: window.scale_factor(),
            speech: Default::default(),
        };
        this.load_file_size(cx);
        this.open(None, cx);
        this
    }

    /// A restored tab counts as opened when the user turns to it.
    pub(crate) fn count_open(&mut self) {
        if self.recent_mark.activate(self.status == Status::Open) {
            self.library.mark_opened(&self.path);
        }
    }

    /// The file name without its extension (the tab icon shows the type):
    /// what tabs, the window title and dialogs call the document. The embedded title is often missing, stale ("Microsoft
    /// Word - draft3.doc") or typed in a legacy font, so it only shows as
    /// [`Self::doc_title`].
    /// A data file (JSON, a log, `.env`…) keeps its extension, as a code
    /// editor shows it: `settings.ini` and `settings.json` are both open
    /// often, and `.env` has nothing but.
    pub fn title(&self) -> SharedString {
        let name = if code_lang(&self.path).is_some() {
            self.path.file_name()
        } else {
            self.path.file_stem()
        };
        SharedString::from(
            name.map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
        )
    }

    /// The document's own title, when it has a readable one that says more
    /// than the file name.
    pub fn doc_title(&self) -> Option<String> {
        let t = self.info.as_ref()?.title.as_deref()?;
        let t = kitab_core::meaningful(t)?;
        let stem = self.path.file_stem().map(|s| s.to_string_lossy());
        (stem.as_deref() != Some(t)).then(|| t.to_string())
    }

    pub fn author(&self) -> Option<String> {
        self.info
            .as_ref()
            .and_then(|i| i.author.clone())
            .filter(|a| kitab_core::meaningful(a).is_some())
    }

    pub fn outline(&self) -> &[OutlineItem] {
        self.info.as_ref().map_or(&[], |i| i.outline.as_slice())
    }

    pub fn page_count(&self) -> usize {
        self.info.as_ref().map_or(0, |i| i.page_count as usize)
    }

    /// The page you are reading: the one taking up most of the view, or the
    /// last page once the scroll reaches the end (it may never fill the view).
    /// Not the page whose top is in view: a thin strip of the previous page
    /// at the top would otherwise count.
    /// The end of the document is in view: scrolled as far as it goes,
    /// nothing still gliding. Going on from here means the next book.
    pub(crate) fn at_end(&self) -> bool {
        if self.status != Status::Open || self.page_count() == 0 || self.glide.is_some() {
            return false;
        }
        let max = self.list.max_offset_for_scrollbar().height;
        let at = -self.list.scroll_px_offset_for_scrollbar().y;
        max <= px(1.0) || at >= max - px(1.0)
    }

    /// The document's page labels, when Settings › Reading › Page numbers
    /// uses them and the file has any.
    pub(crate) fn labels(&self, st: &Style) -> Option<&[String]> {
        if !st.page_labels || self.md.is_some() {
            return None;
        }
        self.info.as_ref()?.page_labels.as_deref()
    }

    /// A page (0-based) as shown: its label, or its number.
    pub(crate) fn page_label(&self, page: usize, st: &Style) -> String {
        self.labels(st)
            .and_then(|l| l.get(page))
            .filter(|l| !l.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| (page + 1).to_string())
    }

    pub fn current_page(&self) -> usize {
        let last = self.page_count().saturating_sub(1);
        let top = self.list.logical_scroll_top().item_ix.min(last);
        let view = self.list.viewport_bounds();
        if view.size.height <= px(0.0) {
            return top;
        }
        let (lo, hi) = (view.top() + px(self.top_inset), view.bottom());
        let whole = |ix: usize| {
            self.list
                .bounds_for_item(ix)
                .is_some_and(|b| b.top() >= lo - px(1.0) && b.bottom() <= hi + px(1.0))
        };
        // Scrolled to the end with the whole last page in view (and not the
        // whole page before it too, or Previous could never leave it).
        let max = self.list.max_offset_for_scrollbar().height;
        let at = -self.list.scroll_px_offset_for_scrollbar().y;
        if last > 0 && max > px(1.0) && at >= max - px(1.0) && whole(last) && !whole(last - 1) {
            return last;
        }
        let mut best = (top, px(0.0));
        for ix in top..=last {
            let Some(b) = self.list.bounds_for_item(ix) else {
                break;
            };
            if b.top() >= hi {
                break;
            }
            let seen = b.bottom().min(hi) - b.top().max(lo);
            if seen > best.1 {
                best = (ix, seen);
            }
        }
        best.0
    }

    /// The zoom shown in the header, as a percentage of actual size, for the current page.
    pub fn zoom_percent(&self) -> u32 {
        let ppt = self.px_per_pt(self.current_page());
        (ppt / PX_PER_PT_AT_100 * 100.0).round() as u32
    }

    pub fn zoom_mode(&self) -> ZoomMode {
        self.zoom
    }

    fn open(&mut self, password: Option<String>, cx: &mut Context<Self>) {
        if self.find.current.is_some() {
            self.find.restored_current = self.find.current;
        }
        self.find.generation += 1;
        self.find.hits.clear();
        self.find.total = 0;
        self.find.current = None;
        self.find.scanned = 0;
        self.find.done = true;
        self.find.suppress_reveal = true;
        self.status = Status::Opening;
        if let Some(place) = self.as_text {
            self.open_code(kitab_md::code::Lang::Plain, place, true, cx);
            return;
        }
        if let Some(lang) = code_lang(&self.path) {
            self.open_code(lang, 0.0, false, cx);
            return;
        }
        if is_markdown_path(&self.path) {
            self.open_markdown(cx);
            return;
        }
        let engine = self.engine.clone();
        let library = self.library.clone();
        let mark = self.recent_mark.opening();
        let style = Self::book_style(cx);
        let keep_files_unlocked = Style::get(cx).keep_files_unlocked;
        self.opened_style = style;
        let path = self.path.clone();
        let tried = password.clone();
        cx.spawn(async move |this, cx| {
            let (result, saved) = cx
                .background_spawn(async move {
                    kitab_os::trace::mark("reader: open");
                    let result = engine.open_styled_released(
                        &path,
                        password.as_deref(),
                        style,
                        keep_files_unlocked,
                    );
                    kitab_os::trace::mark("reader: opened");
                    // Per-file memory (PLAN.md Phase 1): ask the library while still off the UI thread.
                    let saved = result
                        .as_ref()
                        .ok()
                        .and_then(|(_, info)| library.opened(&path, info, mark));
                    (result, saved)
                })
                .await;
            let opened_unlocked = keep_files_unlocked
                && result
                    .as_ref()
                    .is_ok_and(|(_, info)| info.format == kitab_core::Format::Pdf);
            let _ = this.update(cx, |this, cx| {
                this.restore = saved;
                if result.is_ok() {
                    this.open_unlocked = opened_unlocked;
                    if this.recent_mark.opened(mark) {
                        this.library.mark_opened(&this.path);
                    }
                    // Kept in memory only, for tools that reopen the file
                    // (extract, merge); never saved or logged (AGENTS.md rule 13).
                    this.unlock = tried;
                }
                this.on_opened(result, cx)
            });
        })
        .detach();
    }

    /// Open a data or text file straight into the editor, off the UI thread
    /// for the reading. Not kept in the library: a `.env` file's secrets
    /// never show on Home. `place`: how far through to put the caret (0 to
    /// 1); `from_book`: a `.txt` that was showing as a book.
    fn open_code(
        &mut self,
        lang: kitab_md::code::Lang,
        place: f32,
        from_book: bool,
        cx: &mut Context<Self>,
    ) {
        let path = self.path.clone();
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    const MAX_BYTES: u64 = 64 << 20;
                    let meta = std::fs::metadata(&path).map_err(|_| OpenError::NotFound)?;
                    if meta.len() > MAX_BYTES {
                        return Err(OpenError::Unsupported);
                    }
                    let mtime = meta.modified().ok();
                    let bytes = std::fs::read(&path).map_err(|_| OpenError::NotFound)?;
                    // CRLF files edit as LF lines (the editor's own).
                    let text = String::from_utf8_lossy(&bytes).replace("\r\n", "\n");
                    let doc = markdown::code_doc(lang, &text);
                    let info = DocInfo {
                        format: kitab_core::Format::Code,
                        title: None,
                        author: None,
                        page_count: 1,
                        page_sizes: Vec::new(),
                        outline: Vec::new(),
                        permissions: Default::default(),
                        encryption: None,
                        repaired: false,
                        reflowable: false,
                        right_to_left: false,
                        page_labels: None,
                    };
                    Ok((doc, info, text, mtime))
                })
                .await;
            let _ = this.update(cx, |this, cx| match loaded {
                Ok((doc, info, source, mtime)) => {
                    let dir = this
                        .path
                        .parent()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_default();
                    this.md_sel.reset();
                    let mut editor = editor::Editor::for_code(source.clone(), lang, cx);
                    let last = editor.buf.line_count().saturating_sub(1);
                    let line = ((place.clamp(0.0, 1.0) * last as f32).round() as usize).min(last);
                    if line > 0 {
                        let at = editor.buf.offset_at(line, 0);
                        editor.buf.click(at, false);
                        editor.scroll_to_line(line);
                    }
                    this.md = Some(markdown::MdState {
                        block_lines: doc.block_lines.clone(),
                        doc: Arc::new(doc),
                        dir,
                        open_details: Default::default(),
                        source: source.into(),
                        edit: Some(editor),
                        mtime,
                        diagrams: Default::default(),
                        code_scroll: Default::default(),
                        col_widths: Default::default(),
                        col_seen: Default::default(),
                        hbars: Default::default(),
                        from_book,
                    });
                    this.start_watch(cx);
                    this.list.reset(1);
                    this.info = Some(info);
                    this.status = Status::Open;
                    this.take_recovery(cx);
                    this.research_artifact(cx);
                    cx.emit(ReaderEvent::Opened);
                    cx.notify();
                }
                Err(e) => {
                    this.status = Status::Failed(e);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Whether a data or text file is open in the editor (no preview).
    pub fn is_code(&self) -> bool {
        self.md
            .as_ref()
            .and_then(|m| m.edit.as_ref())
            .is_some_and(|e| e.lang.is_some())
    }

    /// A `.txt` file showing as a book (typing turns it into text to edit).
    pub fn is_text_book(&self) -> bool {
        self.md.is_none()
            && self.status == Status::Open
            && self.doc.is_some()
            && self
                .info
                .as_ref()
                .is_some_and(|i| i.format == kitab_core::Format::Txt)
            && self
                .path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("txt"))
    }

    /// Whether Edit (Ctrl+E) has something to do: Markdown, AsciiDoc or a
    /// text book.
    pub fn can_edit(&self) -> bool {
        !self.read_only && ((self.md.is_some() && !self.is_code()) || self.is_text_book())
    }

    /// The text book becomes its text in the editor, at about the place
    /// being read. Its place as a book is saved first, and comes back with
    /// Back to book.
    pub(super) fn start_text_edit(&mut self, cx: &mut Context<Self>) {
        if self.read_only || !self.is_text_book() {
            return;
        }
        let progress = self.reading_state().map_or(0.0, |s| s.progress);
        self.save_now(cx);
        self.close_book_for_reopen(cx);
        self.as_text = Some(progress.clamp(0.0, 1.0));
        self.open(None, cx);
    }

    /// Back to book: the text file shows as a book again (with any saved
    /// edits), where it was being read.
    pub(super) fn back_to_book(&mut self, cx: &mut Context<Self>) {
        self.md = None;
        self.as_text = None;
        self.info = None;
        self.generation += 1;
        self.watch_gen += 1;
        self.open(None, cx);
        cx.notify();
    }

    /// The book's document handed back, its pages and caches dropped, ready
    /// to open again as something else.
    fn close_book_for_reopen(&mut self, cx: &mut Context<Self>) {
        if let Some(doc) = self.doc.take() {
            let engine = self.engine.clone();
            cx.background_spawn(async move { engine.close(doc) })
                .detach();
        }
        self.form.fields.clear();
        self.form.typing = None;
        self.form.choosing = None;
        self.file_annots = None;
        self.cache.clear();
        self.layers = layer::Layers::default();
        self.generation += 1;
        self.watch_gen += 1;
        // Hits were in the book's pages: none in the text yet.
        self.find.generation += 1;
        self.find.hits.clear();
        self.find.total = 0;
        self.find.current = None;
    }

    /// A click on a fold arrow (JSON).
    pub(super) fn toggle_fold_at(&mut self, line: usize, cx: &mut Context<Self>) {
        if let Some(e) = self.md.as_mut().and_then(|m| m.edit.as_mut()) {
            e.toggle_fold(line);
            cx.notify();
        }
    }

    /// Read and parse a Markdown (or AsciiDoc) file off the UI thread.
    fn open_markdown(&mut self, cx: &mut Context<Self>) {
        let (library, path) = (self.library.clone(), self.path.clone());
        let mark = self.recent_mark.opening();
        let syntax = kitab_md::Syntax::from_path(&path);
        cx.spawn(async move |this, cx| {
            let loaded = cx
                .background_spawn(async move {
                    // Large enough for any real document, small enough to refuse a disk image.
                    const MAX_BYTES: u64 = 64 << 20;
                    let meta = std::fs::metadata(&path).map_err(|_| OpenError::NotFound)?;
                    if meta.len() > MAX_BYTES {
                        return Err(OpenError::Unsupported);
                    }
                    let mtime = meta.modified().ok();
                    let bytes = std::fs::read(&path).map_err(|_| OpenError::NotFound)?;
                    let text = String::from_utf8_lossy(&bytes);
                    let doc = syntax.parse(&text);
                    let info = DocInfo {
                        format: match syntax {
                            kitab_md::Syntax::Markdown | kitab_md::Syntax::Mdx => {
                                kitab_core::Format::Markdown
                            }
                            kitab_md::Syntax::AsciiDoc => kitab_core::Format::AsciiDoc,
                        },
                        title: doc.title.clone(),
                        author: doc.author.clone(),
                        page_count: doc.blocks.len().max(1) as u32,
                        page_sizes: Vec::new(),
                        outline: markdown::outline(&doc),
                        permissions: Default::default(),
                        encryption: None,
                        repaired: false,
                        reflowable: false,
                        right_to_left: false,
                        page_labels: None,
                    };
                    let saved = library.opened(&path, &info, mark);
                    Ok((doc, info, saved, text.into_owned(), mtime))
                })
                .await;
            let _ = this.update(cx, |this, cx| match loaded {
                Ok((doc, info, saved, source, mtime)) => {
                    this.restore = saved;
                    if this.recent_mark.opened(mark) {
                        this.library.mark_opened(&this.path);
                    }
                    let dir = this
                        .path
                        .parent()
                        .map(|p| p.to_path_buf())
                        .unwrap_or_default();
                    this.md_sel.reset();
                    this.md = Some(markdown::MdState {
                        block_lines: doc.block_lines.clone(),
                        doc: Arc::new(doc),
                        dir,
                        open_details: Default::default(),
                        source: source.into(),
                        edit: None,
                        mtime,
                        diagrams: Default::default(),
                        code_scroll: Default::default(),
                        col_widths: Default::default(),
                        col_seen: Default::default(),
                        hbars: Default::default(),
                        from_book: false,
                    });
                    this.start_watch(cx);
                    if let Some(state) = this.restore {
                        this.zoom = state.zoom;
                    }
                    this.list.reset(info.page_count as usize);
                    this.info = Some(info);
                    this.status = Status::Open;
                    this.take_recovery(cx);
                    this.research_artifact(cx);
                    this.index_text_later(cx);
                    cx.emit(ReaderEvent::Opened);
                    cx.notify();
                }
                Err(e) => {
                    this.status = Status::Failed(e);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn on_opened(
        &mut self,
        result: Result<(DocHandle, DocInfo), OpenError>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok((doc, info)) => {
                // Books keep their saved place as a fraction (see book.rs).
                self.start_book(&info);
                if let Some(state) = self.restore {
                    self.zoom = state.zoom;
                    self.rotation = state.rotation;
                } else if matches!(
                    info.format,
                    kitab_core::Format::Pdf
                        | kitab_core::Format::Xps
                        | kitab_core::Format::Cbz
                        | kitab_core::Format::Cbr
                        | kitab_core::Format::Cb7
                        | kitab_core::Format::Djvu
                ) {
                    // Opened for the first time: sized as Settings › Reading says.
                    self.zoom = Style::get(cx).open_zoom.mode();
                }
                self.list.reset(info.page_count as usize);
                self.doc = Some(doc);
                self.info = Some(info);
                self.status = Status::Open;
                self.password.clear();
                self.take_recovery(cx);
                self.load_marks(cx);
                self.load_bookmarks(cx);
                self.check_signatures(cx);
                self.index_text_later(cx);
                // Opened again after a save that failed: the fields as filled in.
                self.reapply_fields(cx);
                // Showing: look for the file changing on disk.
                self.watch_gen += 1;
                self.start_watch(cx);
                self.present_if_pending(cx);
                self.research_artifact(cx);
                cx.emit(ReaderEvent::Opened);
            }
            Err(OpenError::NeedsPassword) => {
                self.status = Status::NeedsPassword { wrong: false };
                self.focus_password = true;
            }
            Err(OpenError::WrongPassword) => {
                self.status = Status::NeedsPassword { wrong: true };
                self.focus_password = true;
            }
            Err(e) => self.status = Status::Failed(e),
        }
        cx.notify();
    }

    /// The reading state to remember for this document.
    pub fn reading_state(&self) -> Option<ReadingState> {
        // A file in the editor keeps no place of its own (a text book's
        // place as a book was saved when typing began).
        if self.status != Status::Open || self.is_code() {
            return None;
        }
        // A restored place is applied only by layout. Until then the page
        // list still reports page zero, which must not overwrite the saved
        // progress of a tab that has not been drawn yet.
        if self.restore.is_some() {
            return None;
        }
        let top = self.list.logical_scroll_top();
        let page = top.item_ix.min(self.page_count().saturating_sub(1));
        let ppt = self.px_per_pt(page).max(0.01);
        let count = self.page_count().max(1);
        Some(ReadingState {
            locator: Locator::Fixed {
                page: page as u32,
                x: self.pan_x / ppt,
                y: f32::from(top.offset_in_item) / ppt,
            },
            zoom: self.zoom,
            rotation: self.rotation,
            progress: if count > 1 {
                page as f32 / (count - 1) as f32
            } else {
                1.0
            },
        })
    }

    /// Whether all sheets intersecting the viewport have a render available.
    /// Hosts can stage a replacement behind the installed reader and swap only
    /// when this is true; opening a document alone does not mean pixels exist.
    pub fn viewport_render_ready(&self) -> bool {
        if self.status != Status::Open
            || self.viewport.0 <= 0.0
            || self.viewport.1 <= 0.0
            || self.restore.is_some()
            || self.pending_page.is_some()
            || self.pending_anchor.is_some()
        {
            return false;
        }
        let visible = self.visible.load(std::sync::atomic::Ordering::Relaxed);
        let lo = (visible & 0xffff_ffff) as u32;
        let hi = ((visible >> 32) as u32).min(self.page_count().saturating_sub(1) as u32);
        lo <= hi && (lo..=hi).all(|page| self.cache.any_for_page(page, self.rotation).is_some())
    }

    /// Restore a host-owned reading position after layout has measured rows.
    /// Returns false until the viewport exists. Unlike show_page this preserves
    /// the offset inside a page, including the list's top gap.
    pub fn restore_reading_position(
        &mut self,
        state: ReadingState,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.status != Status::Open || self.viewport.0 <= 0.0 || self.viewport.1 <= 0.0 {
            return false;
        }
        if self.rotation != state.rotation {
            self.rotation = state.rotation % 360;
            self.cache.clear();
            self.relayout(cx);
        }
        if self.zoom != state.zoom {
            self.set_zoom_mode(state.zoom, cx);
        }
        let Locator::Fixed { page, x, y } = state.locator;
        let page = (page as usize).min(self.page_count().saturating_sub(1));
        let over = self.row_overhang(self.row_lead(page));
        self.pan_x = (x * self.px_per_pt(page)).clamp(-over, over);
        self.restore = None;
        self.pending_page = None;
        self.pending_anchor = None;
        self.list.scroll_to(ListOffset {
            item_ix: page,
            offset_in_item: px(y.max(0.0) * self.px_per_pt(page)),
        });
        self.last_page = page;
        cx.notify();
        true
    }

    /// Save now (tab closing, app quitting). Runs the store call off the UI thread.
    pub fn save_now(&mut self, cx: &mut Context<Self>) {
        if let Some(state) = self.reading_state() {
            let (library, path) = (self.library.clone(), self.path.clone());
            // The ticket is taken here, in snapshot order on the UI thread: the
            // detached task may finish before or after an earlier/later one.
            let order = crate::library::next_save_order();
            cx.background_spawn(async move { library.save_state_ordered(&path, state, order) })
                .detach();
        }
    }

    /// The tab is closing: hand the document back to the engine (its
    /// memory, helper copies and the file itself). Off the UI thread.
    pub fn release_document(&mut self, cx: &mut Context<Self>) {
        self.closing = true;
        // A save into the PDF closes the document itself (and would open
        // it again afterwards, which `closing` stops).
        if self.markup_saving() {
            self.doc = None;
            return;
        }
        if let Some(doc) = self.doc.take() {
            let engine = self.engine.clone();
            cx.background_spawn(async move { engine.close(doc) })
                .detach();
        }
    }

    /// Save in at most 2 s, once, however much the reader scrolls meanwhile.
    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        if self.save_scheduled {
            return;
        }
        self.save_scheduled = true;
        let timer = cx.background_executor().timer(Duration::from_secs(2));
        cx.spawn(async move |this, cx| {
            timer.await;
            let _ = this.update(cx, |this, cx| {
                this.save_scheduled = false;
                this.save_now(cx);
            });
        })
        .detach();
    }

    // ── geometry ──────────────────────────────────────────────────────────

    fn page_size(&self, ix: usize) -> SizePt {
        let s = self
            .info
            .as_ref()
            .and_then(|i| i.page_sizes.get(ix).copied())
            .unwrap_or(SizePt { w: 612.0, h: 792.0 });
        if self.rotation % 180 == 90 {
            SizePt { w: s.h, h: s.w }
        } else {
            s
        }
    }

    /// Page `ix`'s size in points before the reader's rotation (the space
    /// text, links and hits are in).
    fn raw_page_size(&self, ix: usize) -> SizePt {
        self.info
            .as_ref()
            .and_then(|i| i.page_sizes.get(ix).copied())
            .unwrap_or(SizePt { w: 612.0, h: 792.0 })
    }

    /// Space above page `ix`'s sheet inside its list item.
    fn sheet_top_pad(&self, ix: usize) -> f32 {
        if ix == 0 {
            GAP + self.top_inset
        } else {
            GAP / 2.0
        }
    }

    /// The height of the list item that starts with page `lead`: its page (the
    /// taller one of a spread), the pad above it and the half gap below it.
    fn row_height(&self, lead: usize) -> f32 {
        let height = |p: usize| self.page_size(p).h * self.px_per_pt(p);
        let tallest = match self.row_partner(lead) {
            Some(partner) => height(lead).max(height(partner)),
            None => height(lead),
        };
        self.sheet_top_pad(lead) + tallest + GAP / 2.0
    }

    /// Pages side by side now: any document but Markdown. Books are laid
    /// out at half the width by `book.rs`.
    pub(super) fn spread_on(&self) -> bool {
        self.spread != Spread::Single && self.md.is_none() && self.info.is_some()
    }

    /// The first page of page `ix`'s row (itself in single-page view).
    pub(crate) fn row_lead(&self, ix: usize) -> usize {
        if !self.spread_on() {
            return ix;
        }
        match self.spread {
            Spread::Two => ix - ix % 2,
            Spread::Book if ix == 0 => 0,
            Spread::Book => ix - (ix - 1) % 2,
            Spread::Single => ix,
        }
    }

    /// The page beside row lead `lead`, if it has one.
    fn row_partner(&self, lead: usize) -> Option<usize> {
        if !self.spread_on() || (self.spread == Spread::Book && lead == 0) {
            return None;
        }
        let next = lead + 1;
        (next < self.page_count()).then_some(next)
    }

    /// Which side of its spread page `ix` is on: `Some(true)` on the left,
    /// `Some(false)` on the right, `None` when it stands alone.
    fn spread_side(&self, ix: usize) -> Option<bool> {
        if self.md.is_some() {
            return None;
        }
        let lead = self.row_lead(ix);
        self.row_partner(lead)?;
        Some((ix == lead) != self.spread_rtl)
    }

    /// Page `ix` is in a spread whose two pages stand the same height: they
    /// cast one shadow together, so none falls across the spine.
    fn spread_shares_shadow(&self, ix: usize) -> bool {
        if self.spread_side(ix).is_none() {
            return false;
        }
        let lead = self.row_lead(ix);
        let Some(partner) = self.row_partner(lead) else {
            return false;
        };
        let h = |p: usize| self.page_size(p).h * self.px_per_pt(p);
        (h(lead) - h(partner)).abs() < 0.5
    }

    /// Hit an actual PDF sheet using a window-logical-pixel position. The
    /// returned point is in the page's unrotated point space, as used by links
    /// and compiler source maps. Gaps and margins outside sheets are not hits.
    /// This query neither scrolls nor loads characters or changes selection.
    pub fn hit_test_page(&self, p: Point<Pixels>) -> Option<(u32, kitab_core::PointPt)> {
        if self.status != Status::Open
            || !self.is_pdf()
            || self.viewport.0 <= 0.0
            || self.viewport.1 <= 0.0
            || self.bar.get().is_some_and(|b| b.contains(&p))
            || self.hbar.get().is_some_and(|b| b.contains(&p))
        {
            return None;
        }
        let visible = self.visible.load(std::sync::atomic::Ordering::Relaxed);
        let lo = (visible & 0xffff_ffff) as usize;
        let hi = ((visible >> 32) as usize).min(self.page_count().saturating_sub(1));
        (lo..=hi).find_map(|ix| {
            let bounds = self.sheet_bounds(ix)?;
            if !bounds.contains(&p) {
                return None;
            }
            self.page_point(ix, p).map(|at| (ix as u32, at))
        })
    }

    /// Where page `ix`'s sheet was drawn last frame, in window pixels.
    fn sheet_bounds(&self, ix: usize) -> Option<Bounds<Pixels>> {
        let lead = self.row_lead(ix);
        let item = self.list.bounds_for_item(lead)?;
        let s = self.page_size(ix);
        let ppt = self.px_per_pt(ix);
        let (w, h) = (s.w * ppt, s.h * ppt);
        let y = item.origin.y + px(self.sheet_top_pad(lead));
        let x = match self.row_partner(lead) {
            None => item.origin.x + (item.size.width - px(w)) / 2.0,
            Some(partner) => {
                // Two sheets centred together, SPREAD_GAP apart; the lead on
                // the left (on the right when pages run right to left).
                let width = |p: usize| self.page_size(p).w * self.px_per_pt(p);
                let (lw, pw) = (width(lead), width(partner));
                let left = item.origin.x + (item.size.width - px(lw + SPREAD_GAP + pw)) / 2.0;
                let first_is_left = !self.spread_rtl;
                let on_left = (ix == lead) == first_is_left;
                if on_left {
                    left
                } else {
                    left + px(if first_is_left { lw } else { pw } + SPREAD_GAP)
                }
            }
        };
        // Moved sideways with its row (the row is drawn moved as much).
        let x = x - px(self.row_shift(lead));
        Some(Bounds::new(gpui::point(x, y), gpui::size(px(w), px(h))))
    }

    /// Row `lead`'s width: its page, or both pages of a spread and the gap.
    fn row_width(&self, lead: usize) -> f32 {
        let w = |p: usize| self.page_size(p).w * self.px_per_pt(p);
        match self.row_partner(lead) {
            None => w(lead),
            Some(p) => w(lead) + SPREAD_GAP + w(p),
        }
    }

    /// Where page `ix`'s left edge sits inside its row, in window pixels: 0 for
    /// a single page, the width of the page beside it (plus the gap) in a
    /// spread, and the other way round when pages run right to left.
    fn page_left_in_row(&self, lead: usize, ix: usize) -> f32 {
        let Some(partner) = self.row_partner(lead) else {
            return 0.0;
        };
        let w = |p: usize| self.page_size(p).w * self.px_per_pt(p);
        if ix == lead {
            if self.spread_rtl {
                w(partner) + SPREAD_GAP
            } else {
                0.0
            }
        } else if self.spread_rtl {
            0.0
        } else {
            w(lead) + SPREAD_GAP
        }
    }

    /// How far row `lead` reaches past the window on each side, with a gap
    /// left at its edges (0 when it fits, the usual case).
    fn row_overhang(&self, lead: usize) -> f32 {
        if self.md.is_some() || self.status != Status::Open {
            return 0.0;
        }
        // The noted viewport, not the list's: a row asks while the list is
        // drawing it, and the list's state is borrowed then.
        let view = self.viewport.0;
        if view <= 0.0 {
            return 0.0;
        }
        // Only a page wider than the window moves (fit width can leave it a
        // hair over its margins, which mustn't make the arrows nudge it
        // before turning the page); then a gap is left at its edges.
        let w = self.row_width(lead);
        if w <= view + 0.5 {
            return 0.0;
        }
        (w + 2.0 * GAP - view) / 2.0
    }

    /// How far row `lead` is drawn moved left (right when negative).
    fn row_shift(&self, lead: usize) -> f32 {
        let o = self.row_overhang(lead);
        self.pan_x.clamp(-o, o)
    }

    /// Move the pages sideways by `dx` pixels (positive shows more of the
    /// right). False when the page in view can't move that way.
    fn pan_by(&mut self, dx: f32, cx: &mut Context<Self>) -> bool {
        let o = self.row_overhang(self.row_lead(self.current_page()));
        let before = self.pan_x.clamp(-o, o);
        let after = (before + dx).clamp(-o, o);
        self.pan_x = after;
        if (after - before).abs() < 0.01 {
            return false;
        }
        self.scrolled = true;
        cx.notify();
        true
    }

    /// Whether a pointer is over an actual extracted character, rather than
    /// the blank area around a page.
    fn text_at_point(&mut self, p: Point<Pixels>, cx: &mut Context<Self>) -> bool {
        let Some((page, _)) = self.end_at(p, cx) else {
            return false;
        };
        let page_ix = page as usize;
        let Some(b) = self.sheet_bounds(page_ix) else {
            return false;
        };
        let Some(chars) = self.layers.chars.get(&page).cloned() else {
            return false;
        };
        let (x, y) = crate::reader::geom::view_to_point(
            f32::from(p.x - b.origin.x),
            f32::from(p.y - b.origin.y),
            self.raw_page_size(page_ix),
            self.rotation,
            self.px_per_pt(page_ix),
        );
        pointer::text_hit(&chars, x, y)
    }

    /// The hand is out: the hand tool, or Space held.
    pub fn hand_on(&self) -> bool {
        (self.hand || self.space_hand.is_some()) && self.status == Status::Open && self.md.is_none()
    }

    /// The dock's hand, or Ctrl+K › Hand tool.
    pub(super) fn toggle_hand(&mut self, cx: &mut Context<Self>) {
        self.hand = !self.hand;
        self.hand_drag = None;
        cx.notify();
    }

    /// The pointer's cursor over the pages while the hand is out.
    fn hand_cursor(&self) -> gpui::CursorStyle {
        if self.hand_drag.is_some() {
            gpui::CursorStyle::ClosedHand
        } else {
            gpui::CursorStyle::OpenHand
        }
    }

    /// Space or Page Down: down a screen, or on to the next file at the end.
    fn screen_down(&mut self, cx: &mut Context<Self>) {
        if self.at_end() {
            cx.emit(ReaderEvent::PastEnd);
        } else {
            self.glide_by(self.viewport.1 * 0.9, cx)
        }
    }

    /// Page `ix`'s size in points as shown (rotation applied).
    pub fn page_size_pt(&self, ix: usize) -> SizePt {
        self.page_size(ix)
    }

    /// Logical pixels per point for page `ix` in the current zoom mode. Fit modes
    /// fit each page on its own, so mixed sizes keep their shape (PLAN.md §3.3).
    fn px_per_pt(&self, ix: usize) -> f32 {
        if self.md.is_some() {
            return self.md_scale() * PX_PER_PT_AT_100;
        }
        let s = self.page_size(ix);
        let (vw, vh) = self.viewport;
        let (vw, vh) = (
            if vw > 0.0 { vw } else { 1000.0 },
            if vh > 0.0 { vh } else { 800.0 },
        );
        // Side by side, each page gets half the width.
        let across = if self.spread_on() { 2.0 } else { 1.0 };
        let fit_w =
            ((vw - 2.0 * GAP - (across - 1.0) * SPREAD_GAP) / across).max(80.0) / s.w.max(1.0);
        let fit_h = ((vh - 2.0 * GAP).max(80.0)) / s.h.max(1.0);
        match self.zoom {
            ZoomMode::FitWidth => fit_w,
            ZoomMode::FitPage => fit_w.min(fit_h),
            ZoomMode::ActualSize => PX_PER_PT_AT_100,
            ZoomMode::Custom(z) => z * PX_PER_PT_AT_100,
        }
    }

    /// Re-measure every page (zoom, rotation or viewport changed), keeping the reading position.
    fn relayout(&mut self, cx: &mut Context<Self>) {
        let top = self.list.logical_scroll_top();
        let count = self.page_count();
        // A stale index (the list was reset against another count, or a row that
        // no longer exists) must not become "the last page": that is how a zoom
        // used to jump to the end of the document.
        let item = top.item_ix.min(count.saturating_sub(1));
        let page = self.row_lead(item).min(count.saturating_sub(1));
        kitab_os::trace::mark(&format!(
            "relayout top_item={} offset={:.1} page={page} count={count} ppt={:.3} \
             zoom={:?} vw={:.1} vh={:.1}",
            top.item_ix,
            f32::from(top.offset_in_item),
            self.px_per_pt(page),
            self.zoom,
            self.viewport.0,
            self.viewport.1,
        ));
        let before = self.row_height(item);
        let fraction = if before > 0.0 {
            (f32::from(top.offset_in_item) / before).clamp(0.0, 1.0)
        } else {
            0.0
        };
        // Only a new scale or rotation makes queued renders stale. A taller
        // or shorter view, or the title bar settling at start-up, keeps them
        // (each page was otherwise rendered twice or three times on open).
        let sig = (
            (self.px_per_pt(page) * 1000.0).round() as i64,
            self.rotation,
        );
        if self.layout_sig != Some(sig) {
            if self.layout_sig.is_some() {
                self.zoomed_at = Some(std::time::Instant::now());
            }
            self.layout_sig = Some(sig);
            self.generation += 1;
            if !self.infinite_zoom || !self.zoom_gesture_active() {
                self.tiles.drop_other_generations(self.generation);
            }
            if let Some(doc) = self.doc {
                let (engine, generation) = (self.engine.clone(), self.generation);
                cx.background_spawn(async move { engine.set_generation(doc, generation) })
                    .detach();
            }
            self.pending.clear();
        }
        self.list.reset(self.page_count());
        // While a zoom is in flight the anchor decides the position: scrolling to
        // a fraction of the old row here fights it, and on a fast run the two
        // targets interleave into a jump to another page.
        if self.pending_anchor.is_none() {
            let after = self.row_height(item);
            self.list.scroll_to(ListOffset {
                item_ix: item,
                offset_in_item: px(fraction * after),
            });
        }
        cx.notify();
    }

    /// Apply the same page-point anchor before and after the list lays out.
    /// Reusing it during a burst avoids sampling an unapplied previous offset.
    fn settle_anchor(&mut self) {
        let Some(anchor) = self.pending_anchor.take() else {
            return;
        };
        if self.viewport.1 <= 0.0 || self.page_count() == 0 {
            self.pending_anchor = Some(anchor);
            return;
        }
        let page = anchor.page.min(self.page_count() - 1);
        let down = if anchor.viewport.1 > 0.0 {
            anchor.down * self.viewport.1 / anchor.viewport.1
        } else {
            self.viewport.1 * 0.5
        };
        let across = if anchor.viewport.0 > 0.0 {
            anchor.across * self.viewport.0 / anchor.viewport.0
        } else {
            0.0
        };
        self.pan_x = anchor.x_pt * self.px_per_pt(page) - across;
        self.put_spot_at((page, anchor.point_pt), down);
        if self
            .zoom_at
            .is_some_and(|seen| seen.elapsed() < Duration::from_millis(300))
        {
            self.pending_anchor = Some(anchor);
        }
    }
    fn set_zoom(&mut self, zoom: ZoomMode, cx: &mut Context<Self>) {
        self.set_zoom_at(zoom, None, cx);
    }

    /// How tall row `ix` is drawn at the current zoom: nothing for the second
    /// page of a spread, which sits beside its lead.
    fn row_px(&self, ix: usize) -> f32 {
        if self.row_lead(ix) != ix {
            return 0.0;
        }
        self.row_height(ix)
    }

    /// The page point `y` pixels below the view's top. Pads and gaps are
    /// logical pixels, so a row fraction would drift when the page scales.
    fn spot_at(&self, y: f32) -> (usize, f32) {
        let n = self.page_count();
        if n == 0 {
            return (0, 0.0);
        }
        let top = self.list.logical_scroll_top();
        let mut ix = self.row_lead(top.item_ix.min(n - 1));
        let mut left = f32::from(top.offset_in_item) + y.max(0.0);
        loop {
            let h = self.row_px(ix);
            if h > 0.0 && (left < h || ix == self.row_lead(n - 1)) {
                let pad = self.sheet_top_pad(ix);
                let page = match self.row_partner(ix) {
                    Some(other) if left - pad > self.page_size(ix).h * self.px_per_pt(ix) => other,
                    _ => ix,
                };
                return (
                    page,
                    geom::point_in_row(left, pad, self.px_per_pt(page))
                        .clamp(0.0, self.page_size(page).h),
                );
            }
            left -= h;
            ix += 1;
        }
    }

    /// Scroll so that `spot` (from [`Self::spot_at`]) is `y` pixels below
    /// the top of the view.
    fn put_spot_at(&mut self, (page, point_pt): (usize, f32), y: f32) {
        let page = page.min(self.page_count().saturating_sub(1));
        let y = y.max(0.0);
        let mut ix = self.row_lead(page);
        let mut offset = self.sheet_top_pad(ix) + point_pt * self.px_per_pt(page) - y;
        while offset < 0.0 && ix > 0 {
            ix = self.row_lead(ix - 1);
            offset += self.row_px(ix);
        }
        let last = (self.row_px(ix) - y).max(0.0);
        self.list.scroll_to(ListOffset {
            item_ix: ix,
            offset_in_item: px(offset.clamp(0.0, last)),
        });
    }

    /// The page point to hold during a zoom: under the pointer when it is
    /// inside the view, otherwise at the middle. Reuse it during a rapid
    /// pinch burst while the same pointer spot is still being reported.
    fn zoom_anchor_at(&self, at: Option<Point<Pixels>>) -> ZoomAnchor {
        let view = self.list.viewport_bounds();
        let (across, down) = match at {
            Some(p) if view.contains(&p) => (
                f32::from(p.x - view.origin.x) - f32::from(view.size.width) / 2.0,
                f32::from(p.y - view.origin.y),
            ),
            _ => (0.0, f32::from(view.size.height) / 2.0),
        };
        let burst = self
            .zoom_at
            .is_some_and(|seen| seen.elapsed() < Duration::from_millis(300));
        self.pending_anchor
            .filter(|anchor| {
                burst && (anchor.across - across).abs() < 1.0 && (anchor.down - down).abs() < 1.0
            })
            .unwrap_or_else(|| {
                let (page, point_pt) = self.spot_at(down);
                ZoomAnchor {
                    page,
                    point_pt,
                    x_pt: (self.row_shift(self.row_lead(page)) + across)
                        / self.px_per_pt(page).max(0.01),
                    across,
                    down,
                    viewport: self.viewport,
                }
            })
    }

    fn current_zoom_factor(&self) -> f32 {
        self.px_per_pt(self.current_page()) / PX_PER_PT_AT_100
    }

    fn cancel_zoom_glide(&mut self) {
        self.zoom_glide = None;
        self.zoom_glide_serial = self.zoom_glide_serial.wrapping_add(1);
    }

    /// Stop waiting for a zoom gesture. A pending timer keeps its old serial
    /// and can no longer clear a later gesture or delay an explicit relayout.
    fn cancel_zoom_gesture(&mut self) {
        self.zoom_gesture_serial = self.zoom_gesture_serial.wrapping_add(1);
        self.zoom_gesture_until = None;
    }

    /// Mark a continuous zoom as in flight. Page and tile renders wait until
    /// this hold expires, while the last raster stretches to the live size.
    fn hold_zoom_gesture(&mut self, cx: &mut Context<Self>) {
        self.zoom_gesture_serial = self.zoom_gesture_serial.wrapping_add(1);
        let serial = self.zoom_gesture_serial;
        self.zoom_gesture_until = Some(std::time::Instant::now() + PINCH_SETTLE);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PINCH_SETTLE).await;
            let _ = this.update(cx, |r, cx| {
                if r.zoom_gesture_serial == serial {
                    r.zoom_gesture_until = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn zoom_gesture_active(&self) -> bool {
        self.zoom_gesture_until
            .is_some_and(|until| std::time::Instant::now() < until)
    }

    /// Apply an absolute zoom and keep one fixed page-point anchor. `held` is
    /// used by a glide (sampled once); direct input may reuse or resample it.
    fn apply_zoom_with_anchor(
        &mut self,
        zoom: ZoomMode,
        at: Option<Point<Pixels>>,
        held: Option<ZoomAnchor>,
        cx: &mut Context<Self>,
    ) {
        if self.is_book() {
            // Actual size (Ctrl+0) puts the text size back; a book page
            // otherwise always fits the width.
            if zoom == ZoomMode::ActualSize {
                cx.emit(ReaderEvent::BookText(crate::settings::BOOK_TEXT_DEFAULT));
            }
            return;
        }
        apply_zoom_change(
            self.zoom,
            zoom,
            self.is_pdf() && pdf_zoom_idempotent_enabled(),
            || {
                let anchor = held.unwrap_or_else(|| self.zoom_anchor_at(at));
                self.pending_anchor = Some(anchor);
                self.zoom_at = Some(std::time::Instant::now());
                self.zoom = zoom;
                self.relayout(cx);
                self.settle_anchor();
                self.schedule_save(cx);
            },
        );
    }

    /// Zoom, keeping the part of the page under `at` (the pointer, for
    /// Ctrl+wheel and a pinch) where it is; without one, the part in the
    /// middle of the window (GitHub #29: the pages used to slide away).
    fn set_zoom_at(&mut self, zoom: ZoomMode, at: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        self.cancel_zoom_glide();
        self.cancel_zoom_gesture();
        self.apply_zoom_with_anchor(zoom, at, None, cx);
    }

    /// One frame of a wheel/button zoom transition. Each frame multiplies the
    /// live scale towards the accumulated target; the final frame equals the
    /// requested factor exactly (so 100 % and Fit widths land on round values).
    fn zoom_glide_step(&mut self, cx: &mut Context<Self>) {
        if self.parked || self.closing || self.status != Status::Open {
            self.cancel_zoom_glide();
            self.cancel_zoom_gesture();
            return;
        }
        let Some(glide) = self.zoom_glide.as_mut() else {
            return;
        };
        let now = std::time::Instant::now();
        let dt = glide
            .last
            .map(|last| now.saturating_duration_since(last).as_secs_f32())
            .unwrap_or(1.0 / 60.0)
            .clamp(0.0, 0.05);
        glide.last = Some(now);
        let (target, anchor) = (glide.target, glide.anchor);
        let current = self.current_zoom_factor();
        let (next, done) = zoom_glide_next(current, target, dt);
        if done {
            self.zoom_glide = None;
            self.zoom_prefetch_until = Some(std::time::Instant::now() + PINCH_SETTLE);
            self.wake_after(PINCH_SETTLE, cx);
            // The target is reached. Do not keep the just-finished glide in
            // the gesture hold for another PINCH_SETTLE: that delayed the
            // first sharp request even though the sheet was already still.
            // A continuous pinch still uses its own hold below, and a new
            // wheel notch starts a fresh glide and hold.
            self.cancel_zoom_gesture();
        } else {
            self.hold_zoom_gesture(cx);
        }
        self.apply_zoom_with_anchor(ZoomMode::Custom(next), None, Some(anchor), cx);
    }

    /// Book the next glide frame. A new input cancels the old timer by moving
    /// the serial, just as scroll glides coalesce tasks instead of stacking.
    fn zoom_glide_schedule(&mut self, cx: &mut Context<Self>) {
        if self.zoom_glide.is_none() {
            return;
        }
        self.zoom_glide_serial = self.zoom_glide_serial.wrapping_add(1);
        let serial = self.zoom_glide_serial;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_micros(16_667))
                .await;
            let _ = this.update(cx, |r, cx| {
                if r.zoom_glide_serial == serial && r.zoom_glide.is_some() {
                    r.zoom_glide_step(cx);
                    if r.zoom_glide.is_some() {
                        r.zoom_glide_schedule(cx);
                    }
                }
            });
        })
        .detach();
    }

    /// Multiplicative zoom for wheel notches, buttons and the command palette.
    /// A burst adds to the same target so no notch is lost; motion disabled in
    /// Settings applies the result immediately.
    fn zoom_by_factor(&mut self, factor: f32, at: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        if !factor.is_finite()
            || factor <= 0.0
            || self.is_book()
            || self.status != Status::Open
            || self.present.is_some()
        {
            return;
        }
        let current = self.current_zoom_factor();
        let (base, anchor) = match self.zoom_glide.as_ref() {
            Some(glide) => (glide.target, glide.anchor),
            None => (current, self.zoom_anchor_at(at)),
        };
        let target = zoom_scaled(base, factor);
        if (target - base).abs() < 0.00001 {
            return;
        }
        if !Style::get(cx).animations {
            self.cancel_zoom_glide();
            self.cancel_zoom_gesture();
            if self.infinite_zoom {
                self.hold_zoom_gesture(cx);
            }
            self.apply_zoom_with_anchor(ZoomMode::Custom(target), at, None, cx);
            return;
        }
        match self.zoom_glide.as_mut() {
            Some(glide) => glide.target = target,
            None => {
                self.cancel_zoom_glide();
                self.zoom_glide = Some(ZoomGlide {
                    target,
                    anchor,
                    last: None,
                });
            }
        }
        self.zoom_glide_step(cx);
        if self.zoom_glide.is_some() {
            self.zoom_glide_schedule(cx);
        }
    }

    /// A pinch (touch screen or touchpad): zoom by `factor`, continuously.
    /// The pages on screen stretch as the fingers move; the sharp ones are
    /// drawn once the pinch has been still for a moment.
    fn pinch_zoom(&mut self, factor: f32, at: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        // A book's page always fits the window (its zoom is the text size).
        if self.is_book() || !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let current = self.current_zoom_factor();
        let next = zoom_scaled(current, factor);
        if (next - current).abs() < 0.0005 {
            return;
        }
        self.cancel_zoom_glide();
        self.hold_zoom_gesture(cx);
        self.apply_zoom_with_anchor(ZoomMode::Custom(next), at, None, cx);
    }

    fn step_zoom(&mut self, up: bool, at: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        cx.emit(ReaderEvent::UserNavigation { reading: true });
        // A text or data file in the editor: zoom is its text size.
        if self.is_code() {
            cx.emit(ReaderEvent::TextSize(if up { 1.0 } else { -1.0 }));
            return;
        }
        // In a book, zoom is the text size: the page always fits the window.
        if self.is_book() {
            self.step_book_text(up, cx);
            return;
        }
        let factor = if up {
            ZOOM_BUTTON_FACTOR
        } else {
            1.0 / ZOOM_BUTTON_FACTOR
        };
        self.zoom_by_factor(factor, at, cx);
    }

    fn go_to_page(&mut self, page: usize, cx: &mut Context<Self>) {
        self.cancel_zoom_glide();
        self.cancel_zoom_gesture();
        self.pending_anchor = None;
        self.zoom_at = None;
        let page = page.min(self.page_count().saturating_sub(1));
        self.list.scroll_to(ListOffset {
            item_ix: self.row_lead(page),
            offset_in_item: px(0.0),
        });
        cx.notify();
    }

    /// Go to `page` and remember where the reader was, for Alt+Left.
    pub fn jump(&mut self, page: usize, cx: &mut Context<Self>) {
        let page = page.min(self.page_count().saturating_sub(1));
        let here = self.current_page();
        if here != page {
            self.back.push(here);
            if self.back.len() > HISTORY_MAX {
                self.back.remove(0);
            }
            self.forward.clear();
        }
        self.go_to_page(page, cx);
    }

    pub fn jump_to(&mut self, page: u32, cx: &mut Context<Self>) {
        self.jump(page as usize, cx);
    }

    /// Go to `page` and put `rect` (page points) in the middle of the window.
    ///
    /// The Marks panel uses this rather than [`Self::jump_to`]: one page can be
    /// many screens large (a map, a plan, a big drawing), so landing on its top
    /// edge is not finding the mark. The mark is scrolled to the middle, which
    /// also makes it the point the next Ctrl+zoom keeps in place, so zooming in
    /// on it needs no dragging afterwards.
    pub fn jump_to_rect(&mut self, page: u32, rect: RectPt, cx: &mut Context<Self>) {
        let page = (page as usize).min(self.page_count().saturating_sub(1));
        let here = self.current_page();
        if here != page {
            self.back.push(here);
            if self.back.len() > HISTORY_MAX {
                self.back.remove(0);
            }
            self.forward.clear();
        }
        self.go_to_rect(page, rect, cx);
    }

    fn go_to_rect(&mut self, page: usize, rect: RectPt, cx: &mut Context<Self>) {
        let page = page.min(self.page_count().saturating_sub(1));
        let lead = self.row_lead(page);
        let size = self.page_size(page);
        let ppt = self.px_per_pt(page).max(0.01);
        let pad = self.sheet_top_pad(lead);
        let viewport = self.viewport.1;
        // A mark with no area (an empty highlight, a bad annotation) is put at
        // the middle of the page rather than at its top-left corner.
        let (mid_x, mid_y) = if rect.w > 0.0 || rect.h > 0.0 {
            (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5)
        } else {
            (size.w * 0.5, size.h * 0.5)
        };
        let mid_y = mid_y.clamp(0.0, size.h);
        // Down: the sheet starts `pad` below the top of its row.
        let height = self.row_height(lead);
        let offset = geom::offset_for_point(mid_y, viewport, pad, ppt, height);
        self.list.scroll_to(ListOffset {
            item_ix: lead,
            offset_in_item: px(offset),
        });
        // Sideways: a page wider than the window moves so the mark's column is
        // in the middle too. `pan_x` is how far the row is drawn moved left.
        let over = self.row_overhang(lead);
        self.pan_x = if over > 0.0 {
            (self.page_left_in_row(lead, page) + mid_x * ppt - self.row_width(lead) * 0.5)
                .clamp(-over, over)
        } else {
            0.0
        };
        // The next zoom should keep this point; the frame after this scroll
        // takes the anchor and re-applies the same place (a no-op), so even a
        // zoom in the same breath centres on the mark.
        self.pending_anchor = Some(ZoomAnchor {
            page,
            point_pt: mid_y,
            x_pt: self.pan_x / ppt,
            across: 0.0,
            down: viewport * 0.5,
            viewport: self.viewport,
        });
        cx.notify();
    }

    /// Show `page` now, or as soon as the document is open and laid out.
    pub fn show_page(&mut self, page: u32, cx: &mut Context<Self>) {
        if self.status == Status::Open && self.viewport.0 > 0.0 {
            self.jump(page as usize, cx);
        } else {
            self.pending_page = Some(page);
            self.restore = None;
        }
        cx.notify();
    }

    /// Keep the document's text for library search, a little after it
    /// opens and off the UI thread; skipped when the file hasn't changed
    /// since it was last read.
    fn index_text_later(&mut self, cx: &mut Context<Self>) {
        let (engine, library, path) =
            (self.engine.clone(), self.library.clone(), self.path.clone());
        let doc = self.doc;
        let pages = self.page_count().min(5_000) as u32;
        let source = self.md.as_ref().map(|m| m.source.to_string());
        cx.spawn(async move |_, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(3))
                .await;
            cx.background_spawn(async move {
                let mtime = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_millis() as i64);
                if !library.needs_text(&path, mtime) {
                    return;
                }
                let texts: Vec<String> = match (source, doc) {
                    (Some(src), _) => vec![src],
                    (None, Some(doc)) => {
                        let mut out = Vec::with_capacity(pages as usize);
                        for p in 0..pages {
                            // Pages being drawn go first: wait while there
                            // are any (a second at most, so a long scroll
                            // can't hold the index back for ever).
                            for _ in 0..40 {
                                if !engine.rendering() {
                                    break;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(25));
                            }
                            match engine.page_text(doc, p) {
                                Some(t) => out.push(t),
                                // Closed while reading it (the first page
                                // no longer answers either): next time.
                                None if p > 0 && engine.page_text(doc, 0).is_none() => return,
                                // One page that can't be read keeps the
                                // rest of the book searchable.
                                None => out.push(String::new()),
                            }
                        }
                        out
                    }
                    (None, None) => return,
                };
                library.index_text(&path, mtime, texts);
            })
            .await;
        })
        .detach();
    }

    pub fn can_go_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    pub fn history(&mut self, back: bool, cx: &mut Context<Self>) {
        cx.emit(ReaderEvent::UserNavigation { reading: true });
        self.back_hint = None;
        let here = self.current_page();
        let (from, to) = if back {
            (&mut self.back, &mut self.forward)
        } else {
            (&mut self.forward, &mut self.back)
        };
        if let Some(page) = from.pop() {
            to.push(here);
            self.go_to_page(page, cx);
        }
    }

    pub fn zoom_step(&mut self, zoom_in: bool, cx: &mut Context<Self>) {
        self.step_zoom(zoom_in, None, cx);
    }

    pub fn set_zoom_mode(&mut self, mode: ZoomMode, cx: &mut Context<Self>) {
        self.set_zoom(mode, cx);
    }

    pub fn rotate(&mut self, clockwise: bool, cx: &mut Context<Self>) {
        cx.emit(ReaderEvent::UserNavigation { reading: true });
        self.cancel_zoom_glide();
        self.cancel_zoom_gesture();
        self.rotation = (self.rotation + if clockwise { 90 } else { 270 }) % 360;
        self.cache.clear();
        self.relayout(cx);
        self.schedule_save(cx);
    }

    /// Right or left arrow: next or previous page, the other way round in a
    /// book whose pages advance right to left (MANIFEST 04).
    fn page_arrow(&mut self, right: bool, cx: &mut Context<Self>) {
        cx.emit(ReaderEvent::UserNavigation { reading: true });
        // A page wider than the window moves sideways first, as in other
        // readers; at its edge the arrow turns the page as usual.
        if self.pan_by(if right { 60.0 } else { -60.0 }, cx) {
            return;
        }
        if page_arrow_goes_forward(right, self.right_to_left(cx)) {
            if self.at_end() {
                cx.emit(ReaderEvent::PastEnd);
                return;
            }
            self.next_page(cx);
        } else {
            self.prev_page(cx);
        }
    }

    /// Pages advance right to left: the book says so (its package
    /// document), or it's a comic and Settings reads comics as manga.
    /// The page colour for this document: none for books and Markdown
    /// (they take the theme's colours as they lay out).
    pub(crate) fn page_tint(&self, cx: &gpui::App) -> Option<tint::Tint> {
        if self.md.is_some() || self.info.as_ref().is_some_and(|i| i.reflowable) {
            return None;
        }
        let st = Style::get(cx);
        let rgb = |c: kitab_theme::Rgba| {
            let q = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
            [q(c.r), q(c.g), q(c.b)]
        };
        tint::Tint::from_setting(
            st.page_colour,
            rgb(st.theme.colors.bg),
            rgb(st.theme.colors.read),
        )
    }

    /// The sheet's colour before its picture arrives: white, or what the
    /// page colour makes of white (no white flash in Dark or Soft grey).
    pub(crate) fn paper(&self, cx: &gpui::App) -> gpui::Hsla {
        self.page_tint(cx)
            .map_or_else(gpui::white, |t| t.paper().into())
    }

    /// The settings this frame started with (see `frame_style`).
    pub(super) fn shared_style(&self, cx: &gpui::App) -> std::rc::Rc<Style> {
        self.frame_style
            .clone()
            .unwrap_or_else(|| std::rc::Rc::new(Style::get(cx).clone()))
    }

    pub fn right_to_left(&self, cx: &gpui::App) -> bool {
        self.info.as_ref().is_some_and(|i| {
            i.right_to_left
                || (Style::get(cx).comic_rtl
                    && matches!(
                        i.format,
                        kitab_core::Format::Cbz | kitab_core::Format::Cbr | kitab_core::Format::Cb7
                    ))
        })
    }

    pub fn next_page(&mut self, cx: &mut Context<Self>) {
        cx.emit(ReaderEvent::UserNavigation { reading: true });
        // Side by side: the next pair.
        let lead = self.row_lead(self.current_page());
        let last = self.row_partner(lead).unwrap_or(lead);
        self.go_to_page(last + 1, cx);
    }

    pub fn prev_page(&mut self, cx: &mut Context<Self>) {
        cx.emit(ReaderEvent::UserNavigation { reading: true });
        let lead = self.row_lead(self.current_page());
        self.go_to_page(self.row_lead(lead.saturating_sub(1)), cx);
    }

    /// Ctrl+6 / Ctrl+7 / Ctrl+8: one page across, two, or a book's spreads.
    pub fn set_spread(&mut self, spread: Spread, cx: &mut Context<Self>) {
        cx.emit(ReaderEvent::UserNavigation { reading: true });
        // Markdown flows to fit the window: say so, rather than doing
        // nothing (the keys and the palette reached here silently).
        if self.status == Status::Open && !self.can_spread() {
            cx.emit(ReaderEvent::Note(
                "Markdown flows to fit the window, one page across. Two pages and book view are for PDFs, books and comics.".into(),
            ));
            return;
        }
        if self.spread == spread {
            return;
        }
        self.cancel_zoom_glide();
        self.cancel_zoom_gesture();
        self.spread = spread;
        if self.md.is_none() && self.info.is_some() {
            // A book is laid out again at its new page width, at once.
            self.book_now();
            self.relayout(cx);
        }
    }

    pub fn spread(&self) -> Spread {
        self.spread
    }

    /// Whether pages can go side by side here (all but Markdown).
    pub fn can_spread(&self) -> bool {
        self.status == Status::Open && self.md.is_none() && self.info.is_some()
    }

    // ── page field ──

    /// Start typing a page number (Ctrl+G, or a click on the number).
    pub fn edit_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.status != Status::Open || self.md.is_some() {
            return;
        }
        self.page_edit = Some(String::new());
        window.focus(&self.page_focus);
        cx.notify();
    }

    fn confirm_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(ReaderEvent::UserNavigation { reading: true });
        let labels = self.labels(Style::get(cx)).map(<[String]>::to_vec);
        if let Some(text) = self.page_edit.take()
            && let Some(n) = parse_label(&text, labels.as_deref())
                .or_else(|| parse_page(&text, self.page_count()))
        {
            self.jump(n, cx);
        }
        window.focus(&self.focus);
        cx.notify();
    }

    fn cancel_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.page_edit = None;
        window.focus(&self.focus);
        cx.notify();
    }

    // ── editable zoom percentage (page navigator) ──

    /// Click the zoom percentage to type a new one (10–640 %).
    pub(super) fn edit_zoom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.status != Status::Open || self.is_book() || self.present.is_some() {
            return;
        }
        self.zoom_edit = Some(self.zoom_percent().to_string());
        self.zoom_edit_fresh = true;
        window.focus(&self.zoom_focus);
        cx.notify();
    }

    pub(super) fn confirm_zoom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_edit_fresh = false;
        let factor = self
            .zoom_edit
            .take()
            .as_deref()
            .and_then(zoom_factor_from_percent);
        if let Some(factor) = factor
            && self.status == Status::Open
            && !self.is_book()
            && self.present.is_none()
        {
            cx.emit(ReaderEvent::UserNavigation { reading: true });
            self.cancel_zoom_glide();
            self.cancel_zoom_gesture();
            self.apply_zoom_with_anchor(ZoomMode::Custom(factor), None, None, cx);
        }
        window.focus(&self.focus);
        cx.notify();
    }

    pub(super) fn cancel_zoom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_edit = None;
        self.zoom_edit_fresh = false;
        window.focus(&self.focus);
        cx.notify();
    }

    /// Keys in the zoom percentage field. Digits and one decimal point are
    /// accepted; the first digit replaces the current percentage.
    fn on_key_zoom(&mut self, e: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self.zoom_edit.as_mut() else {
            return;
        };
        let k = &e.keystroke;
        if k.key == "backspace" {
            text.pop();
            self.zoom_edit_fresh = false;
        } else if let Some(ch) = k.key_char.as_ref() {
            let ok = ch.chars().all(|c| c.is_ascii_digit() || c == '.');
            if !k.modifiers.control && !k.modifiers.alt && ok && text.len() < 8 {
                if self.zoom_edit_fresh {
                    text.clear();
                    self.zoom_edit_fresh = false;
                }
                if ch != "." || !text.contains('.') {
                    text.push_str(ch);
                }
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn on_key_page(&mut self, e: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let st_labels = self.labels(Style::get(cx)).is_some();
        let Some(text) = self.page_edit.as_mut() else {
            return;
        };
        let k = &e.keystroke;
        if k.key == "backspace" {
            text.pop();
        } else if let Some(ch) = k.key_char.as_ref() {
            // With page labels, letters too ("iv", "A-3").
            let labels = st_labels;
            let ok = ch.chars().all(|c| {
                c.is_ascii_digit() || (labels && (c.is_alphanumeric() || "-. ".contains(c)))
            });
            if !k.modifiers.control && !k.modifiers.alt && ok && text.len() < 16 {
                text.push_str(ch);
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// Scrubber: go to the page under window x `x`.
    fn seek_x(&mut self, x: Pixels, cx: &mut Context<Self>) {
        let Some(b) = self.track.get() else { return };
        let w = f32::from(b.size.width).max(1.0);
        let f = (f32::from(x - b.origin.x) / w).clamp(0.0, 1.0);
        self.scroll_to_fraction(f, cx);
    }

    /// Scroll by `dy` pixels (down is positive): gliding there over a few
    /// frames when Settings › Reading › Smooth scrolling is on, at once
    /// otherwise. More turns of the wheel while it glides add up.
    fn glide_by(&mut self, dy: f32, cx: &mut Context<Self>) {
        cx.emit(ReaderEvent::UserNavigation { reading: false });
        let st = Style::get(cx);
        if st.smooth_scroll && st.animations {
            // Its first step, on the very next frame, covers one frame.
            let glide = self.glide.get_or_insert(Glide {
                left: 0.0,
                at: None,
            });
            glide.left += dy;
        } else {
            self.list.scroll_by(px(dy));
        }
        self.scrolled = true;
        cx.notify();
    }

    /// One frame of smooth scrolling: cover a share of what is left that
    /// depends only on the time gone by (the same glide at 60 and 144 Hz),
    /// fast at first and easing out; about 250 ms in all. The time is
    /// counted in the screen's frames ([`GlidePace`]).
    fn glide_step(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(glide) = self.glide.as_mut() else {
            return;
        };
        let now = std::time::Instant::now();
        let mut pace = GlidePace::shared();
        let dt = pace.step_time(glide.at.map(|at| (now - at).as_secs_f32()));
        pace.share();
        glide.at = Some(now);
        let mut step = glide.left * (1.0 - (-dt / GLIDE_TIME).exp());
        if step.abs() < 1.0 {
            step = glide.left.signum() * glide.left.abs().min(1.0);
        }
        glide.left -= step;
        let done = glide.left.abs() < 0.5;
        self.list.scroll_by(px(step));
        if done {
            self.glide = None;
        } else if Style::get(cx).scroll_60hz {
            // Settings › Reading: 60 steps a second, to save CPU.
            self.glide_next_frame(cx);
        } else {
            window.request_animation_frame();
        }
    }

    /// The glide's next step, a 60 Hz frame from now (Settings › Reading ›
    /// Glide at 60 frames a second): on a 120 to 165 Hz screen that redraws
    /// the window a third as often, for a glide that covers the same distance
    /// in the same time.
    fn glide_next_frame(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.glide_tick, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(GLIDE_FRAME).await;
            let _ = this.update(cx, |r, cx| {
                r.glide_tick = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// Start middle-click scrolling at `at`, or end it. It moves a little
    /// at every frame the screen shows ([`Reader::autoscroll_step`]).
    fn toggle_autoscroll(&mut self, at: Point<Pixels>, cx: &mut Context<Self>) {
        cx.emit(ReaderEvent::UserNavigation { reading: false });
        if self.autoscroll.take().is_none() {
            self.autoscroll = Some(crate::autoscroll::AutoScroll::new(at));
        }
        cx.notify();
    }

    /// One frame of middle-click scrolling: as far as its speed covers in
    /// the screen's frames since the last one ([`GlidePace`]). It used to
    /// move on a 16 ms timer, which Windows fires at 16 or 31 ms: jumps of
    /// up to 60 px at an uneven beat, a judder on a fast screen.
    fn autoscroll_step(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(a) = self.autoscroll.as_mut() else {
            return;
        };
        let now = std::time::Instant::now();
        let (speed, speed_x) = (a.step(), a.step_x());
        if speed == 0.0 && speed_x == 0.0 {
            // At the mark: still until the pointer moves (which draws a
            // frame), so no frames are drawn for nothing.
            a.last = None;
            return;
        }
        let mut pace = GlidePace::shared();
        let dt = pace.step_time(a.last.map(|at| (now - at).as_secs_f32()));
        pace.share();
        a.last = Some(now);
        let k = dt / crate::autoscroll::STEP_TIME;
        // A data or text file: its editor moves, not the page list.
        if let Some(edit) = self
            .md
            .as_ref()
            .and_then(|m| m.edit.as_ref())
            .filter(|e| e.lang.is_some())
        {
            edit.scroll_by(speed * k, speed_x * k);
        } else if speed != 0.0 {
            self.list.scroll_by(px(speed * k));
            self.scrolled = true;
        }
        if speed_x != 0.0 && !self.is_code() {
            self.pan_by(speed_x * k, cx);
        }
        if Style::get(cx).scroll_60hz {
            self.glide_next_frame(cx);
        } else {
            window.request_animation_frame();
        }
    }

    /// The password that opened the document, for tools that reopen the file.
    pub fn unlock(&self) -> Option<String> {
        self.unlock.clone()
    }

    /// A Markdown document (blocks, not pages).
    /// Scroll the Pages pane to the current page next time it shows.
    pub fn reveal_in_pages(&mut self) {
        self.pages.reveal = true;
    }

    /// What printing needs: the open document and its page sizes, or why
    /// this tab can't print.
    pub fn print_source(&self) -> Result<(DocHandle, Vec<SizePt>), &'static str> {
        if self.md.is_some() {
            // Laid out on paper first (Workspace::prepare_md_print).
            return Err("Markdown is laid out for paper before it prints.");
        }
        let (Some(doc), Some(info)) = (self.doc, self.info.as_ref()) else {
            return Err("The document isn't open yet.");
        };
        if self.status != Status::Open {
            return Err("The document isn't open yet.");
        }
        if !info.permissions.print {
            return Err("This PDF's owner doesn't allow printing it.");
        }
        // Print layout supplies its own rotation to the engine. Keep source sizes
        // in document coordinates, independent of the reader's view rotation.
        let sizes = (0..self.page_count())
            .map(|i| self.raw_page_size(i))
            .collect();
        Ok((doc, sizes))
    }

    /// The parsed Markdown, for printing.
    pub fn markdown_doc(&self) -> Option<std::sync::Arc<kitab_md::MdDoc>> {
        self.md.as_ref().map(|m| m.doc.clone())
    }

    pub fn is_markdown(&self) -> bool {
        self.md.is_some()
    }

    /// The document has opened (its facts are in): tools can work on it.
    pub fn info_ready(&self) -> bool {
        self.info.is_some()
    }

    pub fn is_pdf(&self) -> bool {
        self.info
            .as_ref()
            .is_some_and(|i| i.format == kitab_core::Format::Pdf)
    }

    /// A PDF's lock: whether it has a password (or an owner's lock), and
    /// whether its owner restricts what this unlock may do. `None` for other
    /// formats.
    pub fn lock_state(&self) -> Option<(bool, bool)> {
        let i = self
            .info
            .as_ref()
            .filter(|i| i.format == kitab_core::Format::Pdf)?;
        let p = &i.permissions;
        let full = p.print && p.copy && p.annotate && p.fill_forms && p.modify && p.assemble;
        Some((i.encryption.is_some(), !full))
    }

    /// Save one page as PNG (at `dpi`), plain text or a one-page PDF, at `out`.
    /// `done` gets an error message or `None`.
    pub fn save_page(
        &self,
        page: usize,
        kind: PageExport,
        dpi: f32,
        out: PathBuf,
        cx: &mut Context<Self>,
        done: impl FnOnce(Result<PathBuf, String>, &mut App) + 'static,
    ) {
        if self.read_only {
            done(Err("Page export is disabled in this preview.".into()), cx);
            return;
        }
        let Some(doc) = self.doc else { return };
        let engine = self.engine.clone();
        let (src, unlock, rotation, generation) = (
            self.path.clone(),
            self.unlock.clone(),
            self.rotation,
            self.generation,
        );
        cx.spawn(async move |_, cx| {
            let result = cx
                .background_spawn(async move {
                    match kind {
                        PageExport::Image => {
                            let req = RenderRequest {
                                page: page as u32,
                                scale: dpi.clamp(36.0, 600.0) / 72.0,
                                rotation,
                                tile: None,
                                generation,
                            };
                            let bmp = engine
                                .render(doc, req)?
                                .ok_or("the page changed while saving; try again")?;
                            let png = png_from_bgra(bmp.width, bmp.height, bmp.bgra)
                                .ok_or("could not encode the image")?;
                            std::fs::write(&out, png)
                                .map_err(|e| format!("could not save: {e}"))?;
                        }
                        PageExport::Text => {
                            let text = engine.page_text(doc, page as u32).unwrap_or_default();
                            if text.trim().is_empty() {
                                return Err(
                                    "this page has no text (it may be a scanned image)".to_string()
                                );
                            }
                            std::fs::write(&out, text)
                                .map_err(|e| format!("could not save: {e}"))?;
                        }
                        PageExport::Pdf => {
                            engine.extract_pages(&src, unlock.as_deref(), &[page as u32], &out)?
                        }
                    }
                    Ok(out)
                })
                .await;
            let _ = cx.update(|cx| done(result, cx));
        })
        .detach();
    }

    // ── copy ──

    /// Copy one page's text to the clipboard (worked out off the UI thread).
    pub fn copy_page_text(&self, page: usize, cx: &mut Context<Self>) {
        if let Some(text) = self.md_block_text(page) {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            return;
        }
        let Some(doc) = self.doc.filter(|_| self.may_copy()) else {
            return;
        };
        let engine = self.engine.clone();
        cx.spawn(async move |_, cx| {
            let text = cx
                .background_spawn(async move { engine.page_text(doc, page as u32) })
                .await;
            if let Some(text) = text.filter(|t| !t.trim().is_empty()) {
                let _ =
                    cx.update(|cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(text)));
            }
        })
        .detach();
    }

    /// Copy one page as a PNG at 150 dpi.
    pub fn copy_page_image(&self, page: usize, cx: &mut Context<Self>) {
        let Some(doc) = self.doc else { return };
        let engine = self.engine.clone();
        let req = RenderRequest {
            page: page as u32,
            scale: EXPORT_DPI / 72.0,
            rotation: self.rotation,
            tile: None,
            generation: self.generation,
        };
        cx.spawn(async move |_, cx| {
            let png = cx
                .background_spawn(async move {
                    let bmp = engine.render(doc, req).ok().flatten()?;
                    png_from_bgra(bmp.width, bmp.height, bmp.bgra)
                })
                .await;
            if let Some(png) = png {
                let image = gpui::Image::from_bytes(gpui::ImageFormat::Png, png);
                let _ =
                    cx.update(|cx| cx.write_to_clipboard(gpui::ClipboardItem::new_image(&image)));
            }
        })
        .detach();
    }

    // ── rendering ─────────────────────────────────────────────────────────

    fn request(&mut self, ix: usize, key: PageKey, scale: f32, cx: &mut Context<Self>) {
        self.request_as(ix, key, scale, false, cx)
    }

    /// `quick`: a soft preview (its time feeds the preview average).
    fn request_as(
        &mut self,
        ix: usize,
        key: PageKey,
        scale: f32,
        quick: bool,
        cx: &mut Context<Self>,
    ) {
        self.request_for(ix, key, scale, RenderFor::Page { quick }, cx)
    }

    fn request_for(
        &mut self,
        ix: usize,
        key: PageKey,
        scale: f32,
        what: RenderFor,
        cx: &mut Context<Self>,
    ) {
        let Some(doc) = self.doc else { return };
        self.pending.generation(self.generation);
        if self.parked || self.closing {
            return;
        }
        let priority =
            if matches!(&what, RenderFor::Presentation(_)) || self.tiles.seen.contains_key(&ix) {
                0
            } else {
                2
            };
        let viewport_managed = matches!(&what, RenderFor::Page { .. } | RenderFor::Prefetch);
        if viewport_managed {
            if let Some(delay) =
                self.render_retries
                    .remaining(self.generation, &key, std::time::Instant::now())
            {
                self.wake_after(delay, cx);
                return;
            }
        }
        let Some(ticket) = self
            .pending
            .insert_with_policy(key, priority, viewport_managed)
        else {
            return;
        };
        kitab_os::trace::mark(&format!("request page={ix} scale={scale:.3}"));
        let engine = self.engine.clone();
        let req = RenderRequest {
            page: ix as u32,
            scale,
            rotation: self.rotation,
            tile: None,
            generation: self.generation,
        };
        let page = ix as u32;
        let tint = self.page_tint(cx);
        // Only the reading view's renders feed the preview timing.
        let source = match &what {
            RenderFor::Page { quick: false } => "page_demand",
            RenderFor::Page { quick: true } => "quick_demand",
            RenderFor::Prefetch => "prefetch",
            RenderFor::Thumbnail(_) => "thumbnail",
            RenderFor::Presentation(_) => "presentation",
        };
        let mut timing = RenderTrace::enqueue(doc, req, source);
        let is_quick = matches!(&what, RenderFor::Page { quick: true });
        let (wanted, quick): (crate::engine::Wanted, Option<bool>) = match what {
            RenderFor::Page { .. } | RenderFor::Prefetch => {
                let visible = self.visible.clone();
                let wanted: crate::engine::Wanted = Arc::new(move || {
                    let v = visible.load(std::sync::atomic::Ordering::Relaxed);
                    let (lo, hi) = ((v & 0xFFFF_FFFF) as u32, (v >> 32) as u32);
                    page + WANTED_MARGIN >= lo && page <= hi + WANTED_MARGIN
                });
                (wanted, Some(is_quick))
            }
            RenderFor::Thumbnail(wanted) | RenderFor::Presentation(wanted) => (wanted, None),
        };
        let trace = self.trace;
        let requested_generation = self.generation;
        let live_ticket = ticket.clone();
        let wanted: crate::engine::Wanted =
            Arc::new(move || (crate::render_schedule::legacy() || live_ticket.live()) && wanted());
        let wanted = timing.observe_wanted(&ticket, wanted);
        cx.spawn(async move |this, cx| {
            timing.first_poll();
            let permit = crate::render_schedule::acquire(ticket.clone()).await;
            if permit.is_none() {
                timing.cancelled_before_run();
                if let Some(line) = timing.received(&Ok(None)) {
                    cx.background_spawn(async move {
                        crate::render_trace::write_terminal_line(line);
                    })
                    .detach();
                }
                let _ = this.update(cx, |this, cx| {
                    if this.pending.remove(&key, &ticket) {
                        cx.notify();
                    }
                });
                return;
            }
            let result = cx
                .background_spawn(async move {
                    let _permit = permit;
                    let started = std::time::Instant::now();
                    // A tinted page is recoloured on the CPU, so it must come
                    // back as bytes; an untinted one can arrive as the GPU
                    // texture itself (decisions D20).
                    let r = timing.run(|| match tint {
                        Some(t) => engine.render_when(doc, req, wanted).map(|rendered| {
                            rendered.map(|mut bitmap| {
                                t.apply(&mut bitmap.bgra);
                                kitab_core::Rendered::Bytes(bitmap)
                            })
                        }),
                        None if !gpui::kitab_shared_images_available() => engine
                            .render_when(doc, req, wanted)
                            .map(|image| image.map(kitab_core::Rendered::Bytes)),
                        None => engine.render_shared_when(doc, req, wanted),
                    });
                    let took = started.elapsed().as_secs_f32() * 1000.0;
                    if trace {
                        let what = match &r {
                            Ok(Some(rendered)) => {
                                let (width, height) = rendered.size();
                                format!("{width}x{height}")
                            }
                            Ok(None) => "skipped".into(),
                            Err(_) => "failed".into(),
                        };
                        eprintln!(
                            "render page={page} scale={:.2} {what} ms={}",
                            req.scale,
                            started.elapsed().as_millis()
                        );
                    }
                    (r, took, timing)
                })
                .await;
            let (result, took, timing) = result;
            if let Some(line) = timing.received(&result) {
                crate::render_trace::write_line(line);
            }
            let _ = this.update(cx, |this, cx| {
                if !this.pending.remove(&key, &ticket) {
                    return;
                }
                // The scale, rotation or colours changed while this drew: the
                // picture belongs to a generation nothing shows now.
                if requested_generation != this.generation {
                    cx.notify();
                    return;
                }
                if viewport_managed {
                    if matches!(&result, Ok(Some(_))) {
                        this.render_retries.entries.remove(&key);
                    } else {
                        let visible = this.visible.load(std::sync::atomic::Ordering::Relaxed);
                        let (lo, hi) = ((visible & 0xFFFF_FFFF) as u32, (visible >> 32) as u32);
                        let wanted = !this.parked
                            && !this.closing
                            && this.doc == Some(doc)
                            && page + WANTED_MARGIN >= lo
                            && page <= hi.saturating_add(WANTED_MARGIN);
                        if let Some(delay) = this.render_retries.failed(
                            this.generation,
                            key,
                            std::time::Instant::now(),
                            wanted,
                        ) {
                            this.wake_after(delay, cx);
                        }
                    }
                }
                if let (Ok(Some(_)), Some(false)) = (&result, quick) {
                    // Milliseconds per megapixel, not milliseconds: the same
                    // page at 4x costs sixteen times what it does at 1x, and
                    // "is this page slow" has to be asked at the zoom in hand.
                    let size = this.page_size(page as usize);
                    let mpix = (size.w * scale) * (size.h * scale) / 1_000_000.0;
                    this.page_ms.insert(page, took / mpix.max(0.01));
                }
                if let (Ok(Some(_)), Some(quick)) = (&result, quick) {
                    let avg = if quick {
                        &mut this.quick_ms
                    } else {
                        &mut this.sharp_ms
                    };
                    *avg = Some(avg.map_or(took, |a| a * 0.7 + took * 0.3));
                }
                match result {
                    Ok(Some(rendered)) => {
                        let (width, height) = rendered.size();
                        kitab_os::trace::mark(&format!("page {page} rendered ({width}x{height})"));
                        if let Some(since) = this.blank_since.remove(&page) {
                            eprintln!("blank page={page} ms={}", since.elapsed().as_millis());
                        }
                        let bytes = rendered.byte_size();
                        let image = match rendered {
                            kitab_core::Rendered::Bytes(bitmap) => {
                                RgbaImage::from_raw(bitmap.width, bitmap.height, bitmap.bgra)
                                    .map(|buffer| Arc::new(RenderImage::new([Frame::new(buffer)])))
                            }
                            kitab_core::Rendered::Shared(page) => {
                                // A page of ink on paper comes back as coverage
                                // plus the two colours it stands for (D23);
                                // anything else is a colour page.
                                let size = gpui::size(
                                    gpui::DevicePixels(page.width as i32),
                                    gpui::DevicePixels(page.height as i32),
                                );
                                Some(Arc::new(match page.mask {
                                    Some(tint) => RenderImage::kitab_from_shared_texture_masked(
                                        page.handle,
                                        size,
                                        tint.ink,
                                        tint.paper,
                                    ),
                                    None => {
                                        RenderImage::kitab_from_shared_texture(page.handle, size)
                                    }
                                }))
                            }
                        };
                        if this.parked {
                            // The tab went out of sight meanwhile: it keeps
                            // only what it showed (it renders again on return).
                        } else if let Some(image) = image {
                            this.cache.insert(key, image, bytes);
                            cx.notify();
                        }
                    }
                    Ok(None) => kitab_os::trace::mark(&format!("page {page} skipped")),
                    Err(e) => {
                        kitab_os::trace::mark(&format!("page {page} failed {e}"));
                        log::warn!("render failed: {e}");
                    }
                }
            });
        })
        .detach();
    }

    /// Draw at the earliest requested deadline; a later request never delays it.
    fn wake_after(&mut self, d: Duration, cx: &mut Context<Self>) {
        let now = std::time::Instant::now();
        let Some(token) = self.settle_wake.arm(now, d) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer((now + d).saturating_duration_since(std::time::Instant::now()))
                .await;
            let _ = this.update(cx, |r, cx| {
                if r.settle_wake.fired(token) && !r.parked && !r.closing {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Log what the window's atlases hold of the GPU, now and then.
    ///
    /// The engine's trace says how much it keeps; the window keeps a Direct3D
    /// 11 view of every shared texture it painted, and that is the other half
    /// of the process's video memory (D28). Only with `KITAB_PDF_MEM_TRACE` set.
    fn trace_window_gpu(&self) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static FRAME: AtomicU64 = AtomicU64::new(0);
        if std::env::var_os("KITAB_PDF_MEM_TRACE").is_none() {
            return;
        }
        if FRAME.fetch_add(1, Ordering::Relaxed) % 30 != 0 {
            return;
        }
        let (count, bytes) = gpui::kitab_atlas_usage();
        let top = self.list.logical_scroll_top();
        kitab_os::trace::mark(&format!(
            "gpu atlas: {count} textures, {} MB held by the window; scroll={}+{:.1} \
             page={} vh={:.1}",
            bytes / (1024 * 1024),
            top.item_ix,
            f32::from(top.offset_in_item),
            self.current_page(),
            self.viewport.1
        ));
    }

    /// Pages painted from pixels in memory are on the GPU now: let the
    /// copies in memory go (see the `painted` field).
    fn slim_painted(&mut self) {
        let keys: Vec<PageKey> = self.painted.borrow_mut().drain(..).collect();
        for key in keys {
            self.cache.slim(&key);
        }
    }

    /// Page `ix`'s sheet: the page, and its marks, links and fields.
    fn page_sheet(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        // Frame timing: items of one frame are laid out microseconds apart, so
        // a gap over 2 ms starts a new frame. (The list is borrowed here; ask
        // it nothing.)
        if self.trace {
            let now = std::time::Instant::now();
            if let Some(last) = self.last_frame {
                let gap = now - last;
                if gap.as_micros() > 2000 {
                    eprintln!("frame us={}", gap.as_micros());
                }
            }
            self.last_frame = Some(now);
        }
        if self.md.is_some() {
            return self.md_element(ix, cx);
        }
        let st = self.shared_style(cx);
        let size = self.page_size(ix);
        let ppt = self.px_per_pt(ix);
        let (w, h) = (size.w * ppt, size.h * ppt);
        let sf = window.scale_factor();
        // A/B switch: render the page at the layout size only (`KITAB_PDF_RAW_PIXELS`)
        // instead of at layout size x scale factor. Whichever gives the sharper
        // screenshot tells which one the window actually draws at.
        let pixel_sf = if std::env::var_os("KITAB_PDF_RAW_PIXELS").is_some() {
            1.0
        } else {
            sf
        };
        let sharp_scale = ppt * pixel_sf;
        // Too large to draw whole: a smaller picture, sharp tiles on top. A
        // page that renders slowly keeps a small picture at any zoom, so the
        // zoom is followed by tiles rather than by seconds of stretching.
        let slow_page = self
            .page_ms
            .get(&(ix as u32))
            .is_some_and(|per_mpix| per_mpix * ((w * sf) * (h * sf) / 1_000_000.0) >= SLOW_PAGE_MS);
        let sharp_key = PageKey {
            page: ix as u32,
            scale_key: scale_key(sharp_scale),
            rotation: self.rotation,
        };
        // A slow-page sample can persist after we already rendered the exact
        // full-size picture for this target (for example on returning from a
        // deep zoom). Do not cover that sharp page with a redundant tile
        // request or wait for tiles that cannot improve it. The exact cache
        // entry wins regardless of how the page was classified last time.
        let whole_at_target = self.cache.contains(&sharp_key);
        let (device_scale, deep) = if self.present.is_none() && !whole_at_target {
            // A page at fit width needs ~2.4 window-heights of pixels; in a maximised
            // window that is more than DEEP_PIXELS, and the 2-Mpix stand-in would be a
            // 4-5x upscale until tiles arrive (M04023). Give the picture what the
            // viewport asks for, up to 24 Mpix.
            let cap = tiles::viewport_cap_pixels(self.viewport.0, self.viewport.1, sf);
            tiles::picture_scale_capped(sharp_scale, w, h, sf, slow_page, cap)
        } else {
            (sharp_scale, false)
        };
        let key = PageKey {
            page: ix as u32,
            scale_key: scale_key(device_scale),
            rotation: self.rotation,
        };
        // Corners scale with the page so they look the same at every zoom.
        let zoom = (ppt / PX_PER_PT_AT_100).clamp(0.5, 2.0);
        let radius = px(st.page_corners.radius() * zoom);
        // In a spread, the corners at the spine stay square: the pages meet there.
        let side = self.spread_side(ix);
        let zooming = self.zoom_gesture_active();
        let image = match self.cache.get(&key) {
            Some(i) => {
                crate::fire_first_paint(window, cx);
                self.ensure_links(ix as u32, cx);
                self.ensure_fields(ix as u32, cx);
                Some(i)
            }
            None => {
                let any = self.cache.any_for_page(ix as u32, self.rotation);
                // A preview only pays when it is clearly faster than the page.
                let preview_pays = match (self.quick_ms, self.sharp_ms) {
                    (Some(q), Some(s)) => q * 2.0 < s,
                    // Sharp pages are slow here: a soft preview first.
                    (None, Some(s)) => s > 40.0,
                    // Nothing timed yet (opening: the splash already shows
                    // the page), so render it sharp straight away.
                    _ => false,
                };
                if !zooming && any.is_none() && preview_pays {
                    // Nothing yet: a quick soft render first, then the sharp one.
                    let quick = (device_scale * PREVIEW_SCALE).max(0.05);
                    let quick_key = PageKey {
                        scale_key: scale_key(quick),
                        ..key
                    };
                    self.request_as(ix, quick_key, quick, true, cx);
                }
                if any.is_none() && self.trace {
                    self.blank_since
                        .entry(ix as u32)
                        .or_insert_with(std::time::Instant::now);
                }
                // Mid-zoom the size changes every frame: what there is
                // stretches, and the sharp page is drawn once it settles. A
                // slow page also waits out a run of zoom steps.
                let slow = self.page_ms.get(&(ix as u32)).is_some_and(|per_mpix| {
                    per_mpix * ((w * sf) * (h * sf) / 1_000_000.0) >= SLOW_PAGE_MS
                });
                let slow_wait = self
                    .zoomed_at
                    .map(|t| t.elapsed())
                    .filter(|d| slow && *d < SLOW_SETTLE);
                if !zooming && (any.is_none() || slow_wait.is_none()) {
                    self.request(ix, key, device_scale, cx);
                } else if !zooming && let Some(d) = slow_wait {
                    kitab_os::trace::mark(&format!(
                        "defer page={ix} ms={}",
                        (SLOW_SETTLE - d).as_millis()
                    ));
                    self.wake_after(SLOW_SETTLE - d, cx);
                }
                any
            }
        };

        // A page painted from a picture smaller than the sheet is soft: it is
        // the previous scale's image, stretched until the sharp one lands.
        // Worth a trace line, because "zoom in and it stays soft" is a bug
        // report on its own (M02632).
        if let Some(drawn) = &image {
            let have = drawn.size(0).width.0 as f32;
            let want = w * sf;
            if have > 0.0 && want > 0.0 && have < want * 0.9 {
                mark_soft(&format!(
                    "soft page={ix} image={have:.0} sheet={want:.0} scale={device_scale:.3}"
                ));
            }
        }
        // Render the neighbours ahead of time, so the next page is ready when
        // it scrolls in (they queue behind the visible ones).
        let ahead = if self.scroll_dir >= 0 {
            ix + 1
        } else {
            ix.wrapping_sub(1)
        };
        // The next page is always ready before it scrolls in: rendering it
        // only once scrolling began showed it soft, then sharp (flicker).
        let neighbour_handoff = self
            .zoom_prefetch_until
            .is_some_and(|until| std::time::Instant::now() < until);
        if ahead < self.page_count() && !zooming && !neighbour_handoff {
            let ppt_ahead = self.px_per_pt(ahead);
            let size_ahead = self.page_size(ahead);
            let slow_ahead = self.page_ms.get(&(ahead as u32)).is_some_and(|per_mpix| {
                per_mpix
                    * ((size_ahead.w * ppt_ahead * sf) * (size_ahead.h * ppt_ahead * sf)
                        / 1_000_000.0)
                    >= SLOW_PAGE_MS
            });
            let (s, _) = tiles::picture_scale_capped(
                ppt_ahead * sf,
                size_ahead.w * ppt_ahead,
                size_ahead.h * ppt_ahead,
                sf,
                slow_ahead,
                tiles::viewport_cap_pixels(self.viewport.0, self.viewport.1, sf),
            );
            let k = PageKey {
                page: ahead as u32,
                scale_key: scale_key(s),
                rotation: self.rotation,
            };
            if !self.cache.contains(&k) {
                self.request_for(ahead, k, s, RenderFor::Prefetch, cx);
            }
        }
        let tile_els = if deep {
            self.tile_layer(ix, (w, h), sharp_scale, sf, !zooming, cx)
        } else {
            Vec::new()
        };
        let frame = self.turn.clone();
        // Before a fixed page's first bitmap arrives it is painted on plain
        // white paper. That is invisible while the window is still cloaked,
        // but if a slow first render outlasts the reveal timeout (or any later
        // cache miss is slow) a white sheet looks like a blank page. Use a
        // quiet, themed loading surface until there is something to show.
        let waiting_for_page = image.is_none()
            && !self.is_book()
            && self.cache.any_for_page(ix as u32, self.rotation).is_none();
        if waiting_for_page && self.trace {
            self.blank_since
                .entry(ix as u32)
                .or_insert_with(std::time::Instant::now);
        }
        let sheet = div()
            .w(px(w))
            .h(px(h))
            .flex_none()
            // A book is printed on the theme's surface (its pages are
            // rendered on it too). A fixed page waiting for its picture uses
            // the desk colour instead of looking blank white.
            .bg(if waiting_for_page {
                st.c(|c| c.desk)
            } else if self.is_book() {
                st.c(|c| c.bg)
            } else {
                self.paper(cx)
            })
            .map(|d| round_outer(d, radius, side))
            // A spread casts one shadow around both pages (`page_element`):
            // a sheet's own would fall across its partner at the spine.
            .when(!self.spread_shares_shadow(ix), |d| d.shadow(st.sheet()))
            .overflow_hidden()
            .relative()
            .cursor(self.page_pointer(st.smart_pan_select).cursor(false))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |r, e: &MouseDownEvent, window, cx| {
                    if r.hand_off_source_click(
                        e.position,
                        e.modifiers.control || e.modifiers.platform,
                        cx,
                    ) {
                        return;
                    }
                    if r.classify_hit(e.position) == ReaderHit::Link {
                        return;
                    }
                    // A click on the page (not a field) keeps what was
                    // typed in a field and closes a list's choices.
                    r.finish_typing(cx);
                    r.form.choosing = None;
                    // Placing a signature takes the click; a markup
                    // tool draws; otherwise the click selects text.
                    if r.placing {
                        r.place_signature(ix, e, cx);
                    } else if !r.markup_down(ix, e, window, cx) {
                        if Style::get(cx).smart_pan_select && !r.text_at_point(e.position, cx) {
                            cx.emit(ReaderEvent::UserNavigation { reading: false });
                            r.hand_drag = Some(e.position);
                            cx.stop_propagation();
                            cx.notify();
                        } else {
                            r.select_down(ix, e, window, cx)
                        }
                    }
                }),
            )
            // Characters for selection load the first time the pointer is over the page.
            .on_mouse_move(
                cx.listener(move |r, _: &MouseMoveEvent, _, cx| r.ensure_chars(ix as u32, cx)),
            )
            .children(
                image
                    .as_ref()
                    .map(|i| raster::page_image(i.clone(), w, h, radius)),
            )
            // Painted right after the picture, so by then its
            // texture is on the GPU (see `painted`). A husk whose
            // texture has gone asks for another frame, which
            // draws the page again.
            .children(image.as_ref().map(|i| {
                let (husk, painted) = (i.kitab_is_husk(), self.painted.clone());
                let shown = self.cache.peek(&key).is_some_and(|k| k.id == i.id);
                let seen = self.seen_misses;
                let this = cx.weak_entity();
                gpui::canvas(
                    |_, _, _| (),
                    move |_, _, window, cx| {
                        if gpui::kitab_image_misses() != seen {
                            // After this frame: a refresh asked for while
                            // drawing is dropped. Includes a fresh shared
                            // image whose first import failed before slimming.
                            window.defer(cx, |window, _| window.refresh());
                        }
                        if !husk && shown {
                            let first = painted.borrow().is_empty();
                            painted.borrow_mut().push(key);
                            // Once the frame is done, not at the
                            // next one: a window left alone draws
                            // no next frame.
                            if first {
                                window.defer(cx, move |_, cx| {
                                    let _ = this.update(cx, |r, _| r.slim_painted());
                                });
                            }
                        }
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                .w(px(w))
                .h(px(h))
            }))
            .when(self.is_pdf() && self.present.is_none(), |d| {
                d.child(
                    canvas(
                        |_, _, _| (),
                        move |bounds, _, window, _| {
                            if bounds.intersects(&window.content_mask().bounds) {
                                frame.borrow_mut().record(bounds, image, radius);
                            }
                        },
                    )
                    .absolute()
                    .inset_0()
                    .size_full(),
                )
            })
            .children(self.markup_overlay(ix, ppt))
            .children(self.note_pins(ix, ppt, &st, cx))
            .children(self.deleted_outlines(ix, ppt, &st))
            .children(tile_els)
            .children(self.bookmark_ribbon(ix, &st))
            .children(self.speech_marks(ix, ppt, &st))
            .children(self.selection_marks(ix, ppt, &st))
            .children(self.find_marks(ix, ppt, &st))
            .child(self.page_cursor_layer(ix, ppt, st.smart_pan_select, cx))
            .children(self.link_marks(ix, ppt, &st, cx))
            .children(self.select_layer(ix, ppt, &st, cx))
            .children(self.form_layer(ix, ppt, &st, cx))
            .when(waiting_for_page, |d| {
                d.child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(8.0))
                        .child(
                            svg()
                                .path(icon("book"))
                                .size(px(28.0))
                                .text_color(st.ca(|c| c.muted, 0.42)),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(st.ca(|c| c.muted, 0.86))
                                .child(crate::i18n::tr("Preparing page…")),
                        ),
                )
            });
        sheet.into_any_element()
    }

    /// List item `ix`: its page, or (side by side) its pair; the second
    /// page of a pair is drawn in its partner's row, so its own is empty.
    fn page_element(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.md.is_some() {
            return self.page_sheet(ix, window, cx);
        }
        let lead = self.row_lead(ix);
        if lead != ix {
            return div().h(px(0.0)).into_any_element();
        }
        let shift = self.row_shift(ix);
        let row = div()
            .w_full()
            .flex()
            .justify_center()
            .gap(px(SPREAD_GAP))
            .pt(px(self.sheet_top_pad(ix)))
            .pb(px(GAP / 2.0))
            // Zoomed wider than the window: moved sideways (sheet_bounds
            // moves the hit-testing with it).
            .when(shift != 0.0, |d| d.relative().left(px(-shift)));
        let first = self.page_sheet(ix, window, cx);
        let row = match self.row_partner(ix) {
            None => row.child(first),
            Some(p) => {
                let second = self.page_sheet(p, window, cx);
                let (left, right) = if self.spread_rtl {
                    (second, first)
                } else {
                    (first, second)
                };
                let st = Style::get(cx);
                let zoom = (self.px_per_pt(ix) / PX_PER_PT_AT_100).clamp(0.5, 2.0);
                row.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_start()
                        .gap(px(SPREAD_GAP))
                        .rounded(px(st.page_corners.radius() * zoom))
                        .when(self.spread_shares_shadow(ix), |d| d.shadow(st.sheet()))
                        .child(left)
                        .child(right),
                )
            }
        };
        // In a plain wrapper: a list item's own root ignores a relative
        // offset (it has no parent to be offset from).
        div().w_full().child(row).into_any_element()
    }

    // ── actions ───────────────────────────────────────────────────────────

    fn on_key_password(&mut self, e: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let k = &e.keystroke;
        if k.key == "backspace" {
            self.password.pop();
        } else if let Some(ch) = k.key_char.as_ref()
            && !k.modifiers.control
            && !k.modifiers.alt
            && ch.chars().all(|c| !c.is_control())
        {
            self.password.push_str(ch);
        }
        cx.notify();
    }

    fn submit_password(&mut self, _: &SubmitPassword, _: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.status, Status::NeedsPassword { .. }) && !self.password.is_empty() {
            let pw = std::mem::take(&mut self.password);
            self.open(Some(pw), cx);
            cx.notify();
        }
    }

    fn render_status(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let st = Style::get(cx).clone();
        let placeholder = |icon_name: &str, title: String, body: String| {
            div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.0))
                .bg(st.c(|c| c.bg))
                .child(
                    svg()
                        .path(icon(icon_name))
                        .size(px(56.0))
                        .text_color(st.c(|c| c.ring)),
                )
                .child(
                    div()
                        .text_size(px(16.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(st.c(|c| c.text))
                        .child(title),
                )
                .child(
                    div()
                        .max_w(px(420.0))
                        .text_size(st.px(|m| m.ui_text))
                        .text_color(st.c(|c| c.muted))
                        .text_center()
                        .child(body),
                )
        };
        match &self.status {
            Status::Open => None,
            Status::Opening => Some(
                div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(st.c(|c| c.desk))
                    .text_color(st.c(|c| c.faint))
                    .text_size(st.px(|m| m.ui_text))
                    .child("Opening…")
                    .into_any_element(),
            ),
            Status::Failed(e) => {
                let body = match e {
                    OpenError::NotFound => "The file isn't there any more. It may have been moved or deleted.".to_string(),
                    OpenError::Unsupported => "This isn't a document Kitab can read, or the file is damaged beyond repair.".to_string(),
                    OpenError::Failed(_) => "The file is damaged or uses something Kitab can't read yet.".to_string(),
                    _ => "Something went wrong while opening the file.".to_string(),
                };
                let missing = matches!(e, OpenError::NotFound);
                let action = |id: &'static str, label: &'static str, primary: bool| {
                    div()
                        .id(id)
                        .h(st.px(|m| m.control_height))
                        .px(px(14.0))
                        .flex()
                        .items_center()
                        .rounded(st.px(|m| m.control_radius))
                        .text_size(st.px(|m| m.ui_text))
                        .font_weight(FontWeight::MEDIUM)
                        .cursor_pointer()
                        .when(primary, |d| {
                            d.bg(st.c(|c| c.accent)).text_color(st.c(|c| c.bg))
                        })
                        .when(!primary, |d| {
                            d.bg(st.c(|c| c.hover))
                                .text_color(st.c(|c| c.text))
                                .hover(|d| d.bg(st.hover_bg()))
                        })
                        .child(label)
                };
                let path = self.path.display().to_string();
                Some(
                    placeholder("alert", "Kitab can't open this file".into(), body)
                        .child(
                            div()
                                .max_w(px(420.0))
                                .text_size(px(12.0))
                                .text_color(st.c(|c| c.faint))
                                .text_center()
                                .child(path),
                        )
                        .child(
                            div()
                                .mt(px(10.0))
                                .flex()
                                .flex_wrap()
                                .justify_center()
                                .gap(px(8.0))
                                .child(if missing {
                                    action("failed-locate", "Locate…", true).on_click(
                                        cx.listener(|_, _, _, cx| cx.emit(ReaderEvent::Locate)),
                                    )
                                } else {
                                    action("failed-retry", "Try again", true)
                                        .on_click(cx.listener(|r, _, _, cx| r.open(None, cx)))
                                })
                                .when(missing, |d| {
                                    d.child(
                                        action("failed-retry", "Try again", false)
                                            .on_click(cx.listener(|r, _, _, cx| r.open(None, cx))),
                                    )
                                })
                                .when(!missing, |d| {
                                    let path = self.path.clone();
                                    d.child(
                                        action(
                                            "failed-reveal",
                                            if cfg!(target_os = "macos") {
                                                "Show in Finder"
                                            } else {
                                                "Show in folder"
                                            },
                                            false,
                                        )
                                        .on_click(
                                            move |_, _, cx| {
                                                let path = path.clone();
                                                cx.background_spawn(async move {
                                                    let _ = kitab_os::reveal_in_folder(&path);
                                                })
                                                .detach();
                                            },
                                        ),
                                    )
                                })
                                .child(action("failed-forget", "Remove from Home", false).on_click(
                                    cx.listener(|_, _, _, cx| cx.emit(ReaderEvent::Forget)),
                                ))
                                .child(action("failed-close", "Close tab", false).on_click(
                                    cx.listener(|_, _, _, cx| cx.emit(ReaderEvent::CloseMe)),
                                )),
                        )
                        .into_any_element(),
                )
            }
            Status::NeedsPassword { wrong } => {
                let wrong = *wrong;
                let dots: String = "•".repeat(self.password.chars().count());
                // Typing goes straight into the field when the prompt shows.
                if self.focus_password {
                    self.focus_password = false;
                    window.focus(&self.password_focus);
                }
                let focused = self.password_focus.is_focused(window);
                let can_open = !self.password.is_empty();
                Some(
                    placeholder(
                        "lock",
                        "This document is password protected".into(),
                        "Enter the password to open it. Kitab doesn't keep it.".into(),
                    )
                    .child(
                        div()
                            .id("password")
                            .key_context(PROMPT)
                            .track_focus(&self.password_focus)
                            .cursor_text()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|r, _, window, cx| {
                                    window.focus(&r.password_focus);
                                    cx.notify();
                                }),
                            )
                            .on_action(cx.listener(Self::submit_password))
                            .on_key_down(cx.listener(Self::on_key_password))
                            .mt(px(6.0))
                            .w(px(280.0))
                            .h(st.px(|m| m.control_height))
                            .px(px(10.0))
                            .flex()
                            .items_center()
                            .rounded(st.px(|m| m.control_radius))
                            .bg(st.c(|c| c.hover))
                            .shadow(st.well())
                            .border_1()
                            .border_color(if wrong {
                                st.c(|c| c.bad)
                            } else if focused {
                                st.c(|c| c.accent)
                            } else {
                                st.c(|c| c.line)
                            })
                            .text_color(st.c(|c| c.text))
                            .text_size(st.px(|m| m.ui_text))
                            // A long password's dots stay in the box, the newest in view.
                            .overflow_hidden()
                            .when(dots.chars().count() > 30, |d| d.justify_end())
                            .child(if dots.is_empty() {
                                div().text_color(st.c(|c| c.faint)).child("Password")
                            } else {
                                div().flex_none().whitespace_nowrap().child(dots)
                            }),
                    )
                    .child(
                        div()
                            .id("password-open")
                            .mt(px(4.0))
                            .h(st.px(|m| m.control_height))
                            .px(px(18.0))
                            .flex()
                            .items_center()
                            .rounded(st.px(|m| m.control_radius))
                            .text_size(st.px(|m| m.ui_text))
                            .font_weight(FontWeight::MEDIUM)
                            .bg(st.c(|c| c.accent))
                            .text_color(st.c(|c| c.bg))
                            .when(!can_open, |d| d.opacity(0.45))
                            .when(can_open, |d| d.cursor_pointer())
                            .on_click(cx.listener(|r, _, window, cx| {
                                r.submit_password(&SubmitPassword, window, cx)
                            }))
                            .child("Open"),
                    )
                    .child(
                        div()
                            .h(px(18.0))
                            .text_size(px(12.0))
                            .text_color(st.c(|c| c.bad))
                            .child(if wrong {
                                "That password isn't right. Try again."
                            } else {
                                ""
                            }),
                    )
                    .into_any_element(),
                )
            }
        }
    }
}

impl Focusable for Reader {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Render for Reader {
    /// The frame guard (see `Workspace::render`): a panic while drawing this
    /// document shows a note in its place instead of closing Kitab.
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let frame = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.render_frame(window, cx).into_any_element()
        }));
        frame.unwrap_or_else(|_| {
            let st = Style::get(cx).clone();
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .p(px(24.0))
                .bg(st.c(|c| c.bg))
                .text_size(st.px(|m| m.ui_text))
                .text_color(st.c(|c| c.muted))
                .child("This document hit a problem while being drawn. Changes you hadn't saved are kept; close the tab and open it again.")
                .into_any_element()
        })
    }
}

impl Reader {
    /// Every render of an older generation is now unwanted: tell the engine and
    /// the tile workers, so drawings nobody will show stop instead of finishing.
    fn supersede_renders(&mut self, cx: &mut Context<Self>) {
        self.preview_released.extend(self.turn.borrow_mut().reset());
        self.generation += 1;
        let generation = self.generation;
        // Image/tint/contrast changes invalidate pixels, not merely demand.
        // The next paint starts a clean cache in either tile mode.
        self.tiles.clear();
        if let Some(doc) = self.doc {
            let (engine, generation) = (self.engine.clone(), generation);
            cx.background_spawn(async move { engine.set_generation(doc, generation) })
                .detach();
        }
        self.pending.clear();
    }

    fn render_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if crate::render_trace::frame_enabled() {
            let (pending, ready, wanted) = self.tiles.trace_counts(self.generation);
            crate::render_trace::frame(
                self.doc.map(|_| self.current_page() as u32),
                self.current_zoom_factor(),
                self.zoom_gesture_active(),
                self.zoom_glide.is_some(),
                pending,
                ready,
                wanted,
            );
        }
        let st = Style::get(cx).clone();
        self.frame_style = Some(std::rc::Rc::new(st.clone()));
        if st.infinite_zoom != self.infinite_zoom {
            self.infinite_zoom = st.infinite_zoom;
            // Switching raster-key semantics must not compare level ids with
            // layout generations. Drop the working set and repaint under the
            // newly selected policy.
            self.tiles.clear();
            cx.notify();
        }
        if st.image_render != self.image_render {
            self.image_render = st.image_render;
            self.engine.set_image_render_settings(st.image_render);
            // Link previews have their own image and bypass page generations.
            // Closing also makes an in-flight preview's completion irrelevant.
            self.close_link_preview(cx);
            self.cache.clear();
            self.supersede_renders(cx);
            cx.notify();
        }
        // Settings › Reading › Text contrast changed: every page drawn with the old curve is
        // stale, and the cache is keyed by page and scale only, so drop them all (D31).
        if (st.text_gamma - self.text_gamma).abs() > 1.0e-3
            || (st.text_gain - self.text_gain).abs() > 1.0e-3
        {
            self.text_gamma = st.text_gamma;
            self.text_gain = st.text_gain;
            kitab_core::text_contrast::set_text_contrast(st.text_gamma, st.text_gain);
            self.cache.clear();
            self.supersede_renders(cx);
            cx.notify();
        }
        // A zoom queued an anchor; the layout from last frame now has the new scroll range.
        self.settle_anchor();
        self.trace_window_gpu();
        self.scale_factor = window.scale_factor();
        // Settings › Reading › Markdown text size changed: an open Markdown
        // file without a zoom of its own takes the new size now.
        let md_base = f32::from(st.md_text) / 100.0;
        if (md_base - self.md_base).abs() > f32::EPSILON {
            self.md_base = md_base;
            if self.md.is_some() && !matches!(self.zoom, ZoomMode::Custom(_)) {
                self.relayout(cx);
            }
        }
        self.spread_rtl = self.right_to_left(cx);
        // Within what the page in view allows: a value past it (the window
        // grew, or a zoom out) would otherwise jump back on the next zoom.
        let o = self.row_overhang(self.row_lead(self.current_page()));
        self.pan_x = self.pan_x.clamp(-o, o);
        self.note_seen_pages();
        // Page colour or theme changed: the pages are drawn again in it.
        let tint = self.page_tint(cx);
        if tint != self.drawn_tint {
            self.drawn_tint = tint;
            self.cache.clear();
            self.supersede_renders(cx);
            cx.notify();
        }
        // Pages painted last frame are on the GPU: one copy is enough, so
        // the pixels in memory go (a page at fit width on a large screen is
        // tens of megabytes).
        self.slim_painted();
        // The GPU lost its textures (a driver reset, a lost device): pages
        // kept only there are drawn again.
        let misses = gpui::kitab_image_misses();
        if misses != self.seen_misses {
            self.preview_released.extend(self.turn.borrow_mut().reset());
            self.seen_misses = misses;
            // A page or a tile could not be painted from the GPU: the engine's
            // texture for it is gone, so the ones kept only there are dropped and
            // asked for again (decisions D22).
            kitab_os::trace::mark(&format!("image misses {misses}"));
            let pages = self.cache.drop_husks();
            if pages | self.tiles.drop_husks() {
                cx.notify();
            }
        }
        // Free GPU atlas space of pages the cache let go of.
        for image in self.tiles.take_evicted() {
            let _ = window.drop_image(image);
        }
        for image in self.cache.take_evicted() {
            self.turn.borrow_mut().retire(image, window);
        }
        for image in self.preview_released.drain(..) {
            let _ = window.drop_image(image);
        }
        if self.present.is_some() {
            self.glide = None;
            return self.present_view(window, cx);
        }
        self.glide_step(window, cx);
        self.autoscroll_step(window, cx);
        // Markdown's text units are collected afresh as the blocks draw.
        if self.md.is_some() {
            self.md_sel.units.borrow_mut().clear();
        }
        // Fit modes follow the viewport: re-measure when it changes.
        let vb = self.list.viewport_bounds();
        let vp = (f32::from(vb.size.width), f32::from(vb.size.height));
        if vp.0 > 0.0 && (vp.0 - self.viewport.0).abs() > 0.5
            || (vp.1 - self.viewport.1).abs() > 0.5 && vp.1 > 0.0
        {
            self.viewport = vp;
            {
                let win = window.viewport_size();
                kitab_os::trace::mark(&format!(
                    "geom: list={:.1}x{:.1} win={:.1}x{:.1} sf={:.3}",
                    vp.0,
                    vp.1,
                    f32::from(win.width),
                    f32::from(win.height),
                    window.scale_factor()
                ));
            }
            if !matches!(self.zoom, ZoomMode::ActualSize | ZoomMode::Custom(_))
                && self.status == Status::Open
            {
                self.relayout(cx);
            }
        }
        // The list's bounds above are last frame's: after a resize (or the
        // sidebar opening) the new ones are known only once this frame is laid
        // out. Look once more after it and redraw if they moved, or a fit mode
        // would keep the old width until something else redraws (seen with
        // EPUB pages that were already cached). Idle frames redraw nothing.
        cx.on_next_frame(window, |r, _, cx| {
            let vb = r.list.viewport_bounds();
            let (w, h) = (f32::from(vb.size.width), f32::from(vb.size.height));
            let moved = (w - r.viewport.0).abs() > 0.5 || (h - r.viewport.1).abs() > 0.5;
            if w > 0.0 && h > 0.0 && moved {
                cx.notify();
            }
        });
        if self.is_book() {
            self.check_book_layout(cx);
        }
        if self.status == Status::Open && self.viewport.0 > 0.0 {
            if let Some(ReadingState {
                locator: Locator::Fixed { page, x, y },
                ..
            }) = self.restore.take()
            {
                let page = (page as usize).min(self.page_count().saturating_sub(1));
                let over = self.row_overhang(self.row_lead(page));
                self.pan_x = (x * self.px_per_pt(page)).clamp(-over, over);
                let offset = y * self.px_per_pt(page);
                self.list.scroll_to(ListOffset {
                    item_ix: page,
                    offset_in_item: px(offset),
                });
                self.last_page = page;
            }
            if let Some(page) = self.pending_page.take() {
                self.jump(page as usize, cx);
            }
        }
        let inset = st.top_inset();
        if (inset - self.top_inset).abs() > 0.5 {
            self.top_inset = inset;
            if self.status == Status::Open {
                self.relayout(cx);
            }
        }
        {
            let top = self.list.logical_scroll_top().item_ix;
            if self.is_pdf() {
                let moved = top != self.last_top;
                let remaining =
                    self.turn
                        .borrow_mut()
                        .begin(moved, std::time::Instant::now(), window);
                if let Some(remaining) = remaining {
                    self.wake_after(remaining, cx);
                }
            }
            if top != self.last_top {
                self.scroll_dir = if top > self.last_top { 1 } else { -1 };
                self.last_top = top;
                self.scrolled = true;
            }
            let lead = self.row_lead(top);
            let row_bytes = |lead| {
                [Some(lead), self.row_partner(lead)]
                    .into_iter()
                    .flatten()
                    .map(|p| {
                        let s = self.page_size(p);
                        let dev = self.px_per_pt(p) * window.scale_factor();
                        page_image_bytes(s.w, s.h, dev)
                    })
                    .fold(0usize, usize::saturating_add)
            };
            let previous_bytes = if lead > 0 {
                row_bytes(self.row_lead(lead - 1))
            } else {
                0
            };
            // Walk actual rows: the Book cover has one page, the next row
            // two; mixed-size rows need their own pad-aware heights too.
            let rows = (lead..self.page_count())
                .filter(|&p| self.row_lead(p) == p)
                .map(|p| CacheRow {
                    first: p,
                    last: self.row_partner(p).unwrap_or(p),
                    height: self.row_height(p),
                    bytes: row_bytes(p),
                });
            let (lo, hi, need) = page_cache_window(
                f32::from(self.list.logical_scroll_top().offset_in_item),
                self.viewport.1,
                previous_bytes,
                rows,
            );
            self.visible
                .store((hi << 32) | lo, std::sync::atomic::Ordering::Relaxed);
            self.cache.set_budget(cache_budget().max(need));
        }
        let page = self.current_page();
        if page != self.last_page {
            self.last_page = page;
            cx.emit(ReaderEvent::PageChanged);
            self.schedule_save(cx);
        }

        // The splash (a first frame drawn before the GPU window) goes once
        // this tab has something to show: an open Markdown file draws as
        // text, a prompt or an error at once; PDF pages fire when drawn.
        let markdown_open = self.md.is_some() && self.status == Status::Open;
        if markdown_open
            || matches!(
                self.status,
                Status::NeedsPassword { .. } | Status::Failed(_)
            )
        {
            crate::fire_first_paint(window, cx);
        }
        let status = self.render_status(window, cx);
        let this = cx.entity();
        div()
            .id("reader")
            .key_context(READER)
            .track_focus(&self.focus)
            .size_full()
            .relative()
            // The pages above, the status bar pinned below them.
            .flex()
            .flex_col()
            .bg(if self.md.is_some() {
                st.c(|c| c.bg)
            } else {
                st.c(|c| c.desk)
            })
            .on_action(cx.listener(|r, _: &NextPage, _, cx| {
                cx.emit(ReaderEvent::UserNavigation { reading: true });
                if r.at_end() {
                    cx.emit(ReaderEvent::PastEnd);
                } else {
                    r.go_to_page(r.current_page() + 1, cx)
                }
            }))
            .on_action(cx.listener(|r, _: &PrevPage, _, cx| {
                cx.emit(ReaderEvent::UserNavigation { reading: true });
                r.go_to_page(r.current_page().saturating_sub(1), cx)
            }))
            .on_action(cx.listener(|r, _: &PageRight, _, cx| r.page_arrow(true, cx)))
            .on_action(cx.listener(|r, _: &PageLeft, _, cx| r.page_arrow(false, cx)))
            .on_action(cx.listener(|r, _: &FirstPage, _, cx| {
                cx.emit(ReaderEvent::UserNavigation { reading: true });
                r.jump(0, cx)
            }))
            .on_action(cx.listener(|r, _: &LastPage, _, cx| {
                cx.emit(ReaderEvent::UserNavigation { reading: true });
                r.jump(usize::MAX, cx)
            }))
            .on_action(cx.listener(|r, _: &GoToPage, window, cx| r.edit_page(window, cx)))
            .on_action(cx.listener(|r, _: &Find, window, cx| {
                // Words selected: look for them (a paragraph is no query).
                let short = r
                    .selection_preview()
                    .is_some_and(|_| r.selected_text_len() <= 200);
                if short {
                    r.find_selection(window, cx)
                } else {
                    r.open_find(window, cx)
                }
            }))
            .on_action(cx.listener(|r, _: &SaveCopyWithMarks, _, cx| { if !r.read_only { cx.propagate(); } }))
            .on_action(cx.listener(|r, _: &PdfPassword, _, cx| { if !r.read_only { cx.propagate(); } }))
            .on_action(cx.listener(|r, _: &SignPdf, _, cx| { if !r.read_only { cx.propagate(); } }))
            .on_action(cx.listener(|r, _: &PageTools, _, cx| { if !r.read_only { cx.propagate(); } }))
            .on_action(cx.listener(|r, _: &ExtractPages, _, cx| { if !r.read_only { cx.propagate(); } }))
            .on_action(cx.listener(|r, _: &CompressPdf, _, cx| { if !r.read_only { cx.propagate(); } }))
            .on_action(cx.listener(|r, _: &ExportMarkdown, _, cx| { if !r.read_only { cx.propagate(); } }))
            .on_action(cx.listener(|r, _: &ExportText, _, cx| { if !r.read_only { cx.propagate(); } }))
            .on_action(cx.listener(|r, _: &SaveAsPdf, _, cx| { if !r.read_only { cx.propagate(); } }))
            .on_action(cx.listener(|r, _: &MoveToTrashAsk, _, cx| { if !r.read_only { cx.propagate(); } }))
            .on_action(cx.listener(|r, _: &Print, _, cx| { if !r.read_only { cx.propagate(); } }))
            .on_action(cx.listener(|r, _: &ToggleEdit, window, cx| r.toggle_edit(window, cx)))
            .on_action(cx.listener(|r, _: &Copy, _, cx| r.copy_selection(cx)))
            .on_action(cx.listener(|r, _: &SelectAll, window, cx| r.select_all(window, cx)))
            .on_action(cx.listener(|r, _: &Cut, window, cx| r.editor_cut(window, cx)))
            .on_action(cx.listener(|r, _: &Paste, window, cx| r.editor_paste(window, cx)))
            .on_action(cx.listener(|r, _: &ClearSelection, _, cx| {
                // Esc closes a link's preview or a footnote, then puts the pen
                // down, then clears the selection, then stops reading aloud;
                // with nothing left here it goes on to the window (which
                // leaves Focus mode).
                let selected = r.select.range().is_some() || r.md_sel.range().is_some();
                if r.close_link_preview(cx) || r.close_note(cx) {
                } else if r.markup.open {
                    r.toggle_markup(cx)
                } else if selected {
                    r.clear_selection(cx)
                } else if r.reading_aloud().is_some() {
                    r.stop_read_aloud(cx)
                } else {
                    cx.propagate()
                }
            }))
            .on_action(cx.listener(|r, _: &ToggleMarkup, _, cx| {
                if r.can_markup(cx) {
                    r.toggle_markup(cx)
                }
            }))
            .on_action(cx.listener(|r, _: &MarkupUndo, _, cx| r.markup_undo(cx)))
            .on_action(cx.listener(|r, _: &MarkupRedo, _, cx| r.markup_redo(cx)))
            .on_action(cx.listener(|r, _: &SaveMarks, _, cx| r.save_marks(cx)))
            .on_action(cx.listener(|r, _: &ToggleBookmark, _, cx| r.toggle_bookmark(cx)))
            // Del with a mark picked deletes the mark; otherwise the
            // workspace takes it (the file to the trash, GitHub #17).
            .on_action(cx.listener(|r, _: &MoveToTrash, _, cx| {
                if r.read_only { return; }
                if r.markup.selected.is_some() {
                    r.delete_selected_mark(cx);
                } else if !r.placing {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|r, _: &ReadAloud, _, cx| r.toggle_read_aloud(cx)))
            .on_action(cx.listener(|r, _: &StopReading, _, cx| r.stop_read_aloud(cx)))
            .on_action(cx.listener(|r, _: &HighlightSelection, _, cx| {
                if r.can_markup(cx) {
                    r.mark_selection("highlight", cx)
                }
            }))
            .on_action(cx.listener(|r, _: &FindNext, window, cx| r.find_step(true, window, cx)))
            .on_action(cx.listener(|r, _: &FindPrev, window, cx| r.find_step(false, window, cx)))
            // Ctrl (Cmd) held while pointing at a link: its card, after a
            // moment (`arm_peek`), so Ctrl+C or Ctrl+wheel never opens one.
            .on_modifiers_changed(
                cx.listener(|r, e: &gpui::ModifiersChangedEvent, window, cx| {
                    let m = &e.modifiers;
                    if layer::peek_held(m) && !m.shift && !m.alt {
                        if let Some((ix, link)) = r.hover_link.clone() {
                            r.arm_peek(ix, &link, window, cx);
                        }
                    } else {
                        r.disarm_peek();
                    }
                }),
            )
            .capture_key_down(cx.listener(|r, e: &gpui::KeyDownEvent, _, cx| {
                r.disarm_peek();
                // Esc closes a floating card first, wherever focus is (the
                // find field would otherwise take the first Esc).
                if e.keystroke.key == "escape" && !e.keystroke.modifiers.modified() {
                    if r.link_preview.is_some() {
                        r.close_link_preview(cx);
                        cx.stop_propagation();
                    } else if r.note.is_some() {
                        r.close_note(cx);
                        cx.stop_propagation();
                    }
                }
            }))
            .on_action(cx.listener(|r, _: &HistoryBack, _, cx| r.history(true, cx)))
            .on_action(cx.listener(|r, _: &HistoryForward, _, cx| r.history(false, cx)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|r, e: &MouseDownEvent, _, cx| {
                    if r.status == Status::Open {
                        cx.emit(ReaderEvent::ContextMenu(e.position));
                    }
                }),
            )
            // The mouse's back and forward buttons follow history, as in a browser.
            .on_mouse_down(
                MouseButton::Navigate(gpui::NavigationDirection::Back),
                cx.listener(|r, _, _, cx| r.history(true, cx)),
            )
            .on_mouse_down(
                MouseButton::Navigate(gpui::NavigationDirection::Forward),
                cx.listener(|r, _, _, cx| r.history(false, cx)),
            )
            .on_key_down(cx.listener(|r, e: &gpui::KeyDownEvent, window, cx| {
                // A link's or a note's card is open: Enter goes there (unless
                // one of its buttons has focus from Tab: it takes the Enter).
                if e.keystroke.key == "enter"
                    && !e.keystroke.modifiers.modified()
                    && r.focus.is_focused(window)
                {
                    if r.link_preview.is_some() {
                        r.go_to_preview(cx);
                        cx.stop_propagation();
                        return;
                    }
                    if r.note.is_some() {
                        r.go_to_note(cx);
                        cx.stop_propagation();
                        return;
                    }
                }
                if r.placing && e.keystroke.key == "escape" {
                    r.stop_placing(cx);
                    cx.stop_propagation();
                    return;
                }
                // Select: Delete takes the picked mark away, Esc lets it go.
                if r.markup.selected.is_some() {
                    match e.keystroke.key.as_str() {
                        "delete" | "backspace" => {
                            r.delete_selected_mark(cx);
                            cx.stop_propagation();
                            return;
                        }
                        "escape" => {
                            r.markup.selected = None;
                            cx.notify();
                            cx.stop_propagation();
                            return;
                        }
                        _ => {}
                    }
                }
                // A text book: typing (not a shortcut) turns it into text to
                // edit, where it was being read.
                if !r.read_only && r.is_text_book() && r.focus.is_focused(window) && starts_typing(&e.keystroke) {
                    r.start_text_edit(cx);
                    cx.stop_propagation();
                    return;
                }
                r.wake_dock(cx)
            }))
            // Middle-click scrolling: the wheel starts (or ends) it, any
            // other click ends it without doing anything else.
            .capture_any_mouse_down(cx.listener(|r, e: &MouseDownEvent, _, cx| {
                if r.autoscroll.is_some() && e.button != MouseButton::Middle {
                    r.autoscroll = None;
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|r, e: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    r.toggle_autoscroll(e.position, cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|r, _, _, cx| {
                    if r.autoscroll.as_ref().is_some_and(|a| a.dragged) {
                        r.autoscroll = None;
                        cx.notify();
                    }
                }),
            )
            .when(self.autoscroll.is_some(), |d| {
                d.cursor(gpui::CursorStyle::ResizeUpDown)
            })
            .children(
                self.autoscroll
                    .as_ref()
                    .map(|a| crate::autoscroll::mark(a.anchor, &st)),
            )
            .on_mouse_move(cx.listener(|r, e: &MouseMoveEvent, window, cx| {
                // Markdown editing: a drag selection or a scroll bar thumb,
                // followed even when the pointer leaves the editor.
                r.editor_mouse_move(e, window, cx);
                if let Some(a) = r.autoscroll.as_mut() {
                    a.moved(e.position, e.pressed_button == Some(MouseButton::Middle));
                    cx.notify();
                }
                r.wake_dock(cx);
                if let Some(last) = r.hand_drag {
                    if e.pressed_button == Some(MouseButton::Left) {
                        // The page follows the pointer, both ways.
                        let d = e.position - last;
                        r.pan_by(-f32::from(d.x), cx);
                        if d.y != px(0.0) {
                            r.list.scroll_by(-d.y);
                            r.scrolled = true;
                        }
                        r.hand_drag = Some(e.position);
                        cx.notify();
                    } else {
                        r.hand_drag = None;
                        cx.notify();
                    }
                }
                if r.markup.drawing.is_some() || r.markup.moving.is_some() {
                    if e.pressed_button == Some(MouseButton::Left) {
                        r.markup_move(e.position, e.modifiers.shift, cx);
                    } else {
                        r.markup_up(cx);
                    }
                }
                if r.select.dragging {
                    if e.pressed_button == Some(MouseButton::Left) {
                        r.select_move(e.position, cx);
                    } else {
                        r.select_up();
                        cx.notify();
                    }
                }
                if let Some(g) = r.md_hdrag {
                    if e.pressed_button == Some(MouseButton::Left) {
                        r.md_hdrag_to(g, f32::from(e.position.x), cx);
                    } else {
                        r.md_hdrag = None;
                        cx.notify();
                    }
                }
                if let Some(g) = r.md_coldrag.clone() {
                    if e.pressed_button == Some(MouseButton::Left) {
                        r.md_coldrag_to(&g, f32::from(e.position.x), cx);
                    } else {
                        r.md_coldrag = None;
                        cx.notify();
                    }
                }
                if r.md_sel.dragging {
                    if e.pressed_button == Some(MouseButton::Left) {
                        r.md_select_move(e.position, cx);
                    } else {
                        r.md_sel.dragging = false;
                    }
                }
                // The scrubber's drag is followed by the track itself
                // (`track_element`), wherever the pointer goes.
                if r.bar_grab.is_some() {
                    if e.pressed_button == Some(MouseButton::Left) {
                        r.bar_drag_to(e.position.y, cx);
                    } else {
                        r.bar_grab = None;
                        r.finish_scrub(cx);
                        cx.notify();
                    }
                }
                if r.hbar_grab.is_some() {
                    if e.pressed_button == Some(MouseButton::Left) {
                        r.hbar_drag_to(e.position.x, cx);
                    } else {
                        r.hbar_grab = None;
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|r, _, _, cx| {
                    r.dragging = false;
                    r.finish_scrub(cx);
                    if r.hand_drag.take().is_some() {
                        cx.notify();
                    }
                    if r.bar_grab.take().is_some() {
                        cx.notify();
                    }
                    if r.hbar_grab.take().is_some() {
                        cx.notify();
                    }
                    if r.select.dragging {
                        r.select_up();
                        cx.notify();
                    }
                    r.md_sel.dragging = false;
                    if r.md_hdrag.take().is_some() {
                        cx.notify();
                    }
                    if r.md_coldrag.take().is_some() {
                        cx.notify();
                    }
                    r.markup_up(cx);
                    r.editor_mouse_up(cx);
                }),
            )
            .on_action(cx.listener(|r, _: &ScrollDown, _, cx| r.glide_by(64.0, cx)))
            .on_action(cx.listener(|r, _: &ScrollUp, _, cx| r.glide_by(-64.0, cx)))
            .on_action(cx.listener(|r, _: &ScreenDown, _, cx| r.screen_down(cx)))
            // Space: held, the hand is out; let go without having used it,
            // down a screen (on key up). Repeats while held change nothing.
            .on_action(cx.listener(|r, _: &SpaceHand, _, cx| {
                if r.space_hand.is_none() {
                    r.space_hand = Some(false);
                    cx.notify();
                }
            }))
            .on_key_up(cx.listener(|r, e: &gpui::KeyUpEvent, _, cx| {
                if e.keystroke.key == "space"
                    && let Some(used) = r.space_hand.take()
                {
                    r.hand_drag = None;
                    if !used {
                        r.screen_down(cx);
                    }
                    cx.notify();
                }
            }))
            .on_action(cx.listener(|r, _: &ToggleHand, _, cx| r.toggle_hand(cx)))
            .on_action(cx.listener(|r, _: &ScreenUp, _, cx| r.glide_by(-r.viewport.1 * 0.9, cx)))
            .on_action(cx.listener(|r, _: &ZoomIn, _, cx| r.step_zoom(true, None, cx)))
            .on_action(cx.listener(|r, _: &ZoomOut, _, cx| r.step_zoom(false, None, cx)))
            .on_action(cx.listener(|r, _: &FitPage, _, cx| {
                cx.emit(ReaderEvent::UserNavigation { reading: true });
                r.set_zoom(ZoomMode::FitPage, cx)
            }))
            .on_action(cx.listener(|r, _: &FitWidth, _, cx| {
                cx.emit(ReaderEvent::UserNavigation { reading: true });
                r.set_zoom(ZoomMode::FitWidth, cx)
            }))
            .on_action(cx.listener(|r, _: &ActualSize, _, cx| {
                cx.emit(ReaderEvent::UserNavigation { reading: true });
                r.set_zoom(ZoomMode::ActualSize, cx)
            }))
            .on_action(cx.listener(|r, _: &SinglePage, _, cx| r.set_spread(Spread::Single, cx)))
            .on_action(cx.listener(|r, _: &TwoPages, _, cx| r.set_spread(Spread::Two, cx)))
            .on_action(cx.listener(|r, _: &BookView, _, cx| r.set_spread(Spread::Book, cx)))
            .on_action(cx.listener(|r, _: &RotateRight, _, cx| r.rotate(true, cx)))
            .on_action(cx.listener(|r, _: &RotateLeft, _, cx| r.rotate(false, cx)))
            .child({
                let pages = list(self.list.clone(), move |ix, window, cx| {
                    this.update(cx, |r, cx| r.page_element(ix, window, cx))
                })
                .size_full();
                // Editing Markdown: the source beside the live preview.
                let code = self.is_code();
                let body = match self.editor_view(&st, window, cx) {
                    // A data or text file: the editor alone.
                    Some(editor) if code => editor,
                    Some(editor) => div()
                        .flex()
                        .size_full()
                        .child(div().w(gpui::relative(0.5)).h_full().child(editor))
                        .child(div().flex_1().min_w_0().h_full().relative().child(pages))
                        .into_any_element(),
                    None => pages.into_any_element(),
                };
                let hand = self.hand_on();
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .relative()
                    .when(hand, |d| d.cursor(self.hand_cursor()))
                    // The hand takes a press on the pages (not the scroll
                    // bar) before text selection, links or fields see it.
                    .capture_any_mouse_down(cx.listener(|r, e: &MouseDownEvent, _, cx| {
                        let hit = r.classify_hit(e.position);
                        if r.turn.borrow().holding && !matches!(hit, ReaderHit::Scrollbar | ReaderHit::Control) {
                            cx.stop_propagation();
                            return;
                        }
                        if e.button == MouseButton::Left
                            && r.hand_on()
                            && !matches!(hit, ReaderHit::Scrollbar | ReaderHit::Link | ReaderHit::Control)
                            && !(r.read_only && (e.modifiers.control || e.modifiers.platform) && hit == ReaderHit::Page)
                            && r.list.viewport_bounds().contains(&e.position)
                        {
                            cx.emit(ReaderEvent::UserNavigation { reading: false });
                            r.hand_drag = Some(e.position);
                            if let Some(used) = r.space_hand.as_mut() {
                                *used = true;
                            }
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }))
                    .child(body)
                    .when(self.is_pdf() && status.is_none(), |d| {
                        let frame = self.turn.clone();
                        let desk = st.c(|c| c.desk);
                        d.child(canvas(|_, _, _| (), move |bounds, _, window, _| {
                            frame.borrow_mut().paint(bounds, desk, window);
                        }).absolute().inset_0().size_full())
                    })
                    .children(if code { None } else { self.scroll_bar(&st, cx) })
                    .children(if code {
                        None
                    } else {
                        let bar = self.horizontal_scroll_bar(&st, cx);
                        if let Some(path) = std::env::var_os("KITAB_BAR_DEBUG") {
                            use std::io::Write as _;
                            let line = format!(
                                "bar={} hbar_bounds={:?} vbar_bounds={:?} vp={:?} over={:.1} pan_x={:.1}\n",
                                bar.is_some(),
                                self.hbar.get(),
                                self.bar.get(),
                                self.viewport,
                                self.row_overhang(self.row_lead(self.current_page())),
                                self.pan_x
                            );
                            if let Ok(mut f) = std::fs::OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(path)
                            {
                                let _ = f.write_all(line.as_bytes());
                            }
                        }
                        bar
                    })
                    .children(status.map(|s| div().absolute().inset_0().child(s)))
            })
            .children(self.status_bar(&st, cx))
            // Ctrl+wheel zooms. This layer is painted after the list so it sees the
            // wheel first; it has no other handlers, so clicks pass through.
            .child(
                div()
                    .id("wheel-zoom")
                    .absolute()
                    .inset_0()
                    .on_scroll_wheel(cx.listener(|r, e: &ScrollWheelEvent, _, cx| {
                        cx.emit(ReaderEvent::UserNavigation { reading: e.modifiers.control || e.modifiers.platform });
                        r.scrolled = true;
                        // The page moves under the floating cards: they close.
                        r.disarm_peek();
                        if r.link_preview.is_some() {
                            r.close_link_preview(cx);
                        }
                        cx.emit(ReaderEvent::CloseLookup);
                        // A data or text file: the editor scrolls itself. (The
                        // page list it replaced keeps the bounds it had while
                        // loading, which would take the wheel for no one.)
                        // Ctrl+wheel sizes its text, a step per notch (a
                        // touchpad's fine steps add up to one).
                        if r.is_code() {
                            if e.modifiers.control || e.modifiers.platform {
                                let dy = f32::from(e.delta.pixel_delta(px(40.0)).y);
                                r.text_zoom_acc += dy;
                                while r.text_zoom_acc.abs() >= 40.0 {
                                    let up = r.text_zoom_acc > 0.0;
                                    r.text_zoom_acc -= if up { 40.0 } else { -40.0 };
                                    cx.emit(ReaderEvent::TextSize(if up { 1.0 } else { -1.0 }));
                                }
                                cx.stop_propagation();
                            }
                            return;
                        }
                        if e.modifiers.control || e.modifiers.platform {
                            // A pinch (touch screen, touchpad): fine steps,
                            // 200 px for each e-fold of the zoom.
                            if let gpui::ScrollDelta::Pixels(by) = e.delta {
                                r.pinch_zoom(
                                    zoom_factor_for_scroll_pixels(f32::from(by.y)),
                                    Some(e.position),
                                    cx,
                                );
                                cx.stop_propagation();
                                return;
                            }
                            let dy = f32::from(e.delta.pixel_delta(px(20.0)).y);
                            if dy.abs() > 0.5 {
                                r.zoom_by_factor(
                                    zoom_factor_for_scroll_pixels(dy),
                                    Some(e.position),
                                    cx,
                                );
                            }
                            cx.stop_propagation();
                            return;
                        }
                        // Shift and the wheel scroll sideways, as most readers
                        // do; a page no wider than the window keeps scrolling
                        // up and down.
                        if e.modifiers.shift && !e.modifiers.control && !e.modifiers.platform {
                            let step = e.delta.pixel_delta(px(20.0));
                            let by = if step.x != px(0.0) {
                                f32::from(step.x)
                            } else {
                                f32::from(step.y)
                            };
                            if by != 0.0
                                && r.present.is_none()
                                && r.list.viewport_bounds().contains(&e.position)
                                && r.pan_by(-by, cx)
                            {
                                cx.stop_propagation();
                                return;
                            }
                        }
                        // Sideways (a tilting wheel, Shift+wheel, a touchpad
                        // or touch screen): the pages move when they're wider
                        // than the window. The list itself only scrolls up
                        // and down, so a touchpad's up-and-down part still
                        // goes on to it.
                        let dx = f32::from(e.delta.pixel_delta(px(20.0)).x);
                        if dx != 0.0
                            && r.present.is_none()
                            && r.list.viewport_bounds().contains(&e.position)
                        {
                            r.pan_by(-dx, cx);
                            if matches!(e.delta, gpui::ScrollDelta::Lines(_)) {
                                cx.stop_propagation();
                                return;
                            }
                        }
                        // A mouse wheel turns in notches: glide to where it
                        // scrolls instead of jumping there. A touchpad sends
                        // its own fine steps, which go to the list as they are.
                        let gpui::ScrollDelta::Lines(lines) = e.delta else {
                            return;
                        };
                        if lines.x != 0.0
                            || lines.y == 0.0
                            || r.present.is_some()
                            || !r.list.viewport_bounds().contains(&e.position)
                        {
                            return;
                        }
                        // At once when smooth scrolling is off.
                        r.glide_by(-lines.y * WHEEL_LINE, cx);
                        cx.stop_propagation();
                    })),
            )
            .children(self.sticky_hbar(&st, cx))
            .children(self.page_nav(&st, window, cx))
            .children(self.dock_view(&st, inset, window, cx))
            .children(self.edit_button(&st, cx))
            .children(self.find_bar(&st, window, cx))
            .children(self.placing_banner(&st, cx))
            .children(self.markup_bar(&st, window, cx))
            .children(self.writer(&st, cx))
            .children(self.note_view(&st, cx))
            .children(self.link_preview_view(&st, cx))
            .children(self.back_hint_view(&st, cx))
            .child(self.page_gesture_cursor(cx))
            .into_any_element()
    }
}

impl Reader {
    /// Settings › Advanced › Clear cached pages: drop every rendered page;
    /// the visible ones render again on the next frame.
    pub fn drop_cached_pages(&mut self, cx: &mut Context<Self>) {
        self.cache.clear();
        cx.notify();
    }
}

impl Reader {
    /// The page navigator chosen in Settings (DESIGN.md § Scrubber). With
    /// "Hidden", only the Ctrl+G field shows, while it is open.
    /// The navigator's pieces for the chosen style: the page field with a
    /// track, steppers or a total. `None` when nothing shows (Hidden, not editing).
    pub(super) fn nav_parts(
        &self,
        st: &Style,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Vec<AnyElement>> {
        let count = self.page_count().max(1);
        if self.md.is_some() {
            if st.page_nav == PageNav::Hidden {
                return None;
            }
            // How far down it is, from the scroll position itself (the
            // blocks aren't pages; a short document is all in view: 100 %).
            let (fraction, shown) = self.scroll_fraction();
            let percent = if shown >= 0.999 {
                100
            } else {
                (fraction * 100.0).round() as u32
            };
            // As wide as "100 %" whatever it says, the number to the right,
            // so the dock doesn't grow when it reaches 100.
            let read = div()
                .min_w(px(40.0))
                .flex()
                .justify_end()
                .child(format!("{percent} %"))
                .into_any_element();
            // Markdown has no pages: the same styles, in how far through it
            // you are, and the steppers move a screen at a time.
            return Some(match st.page_nav {
                PageNav::Stepper => vec![
                    nav_button("prev-screen", "chevron-left", st)
                        .tip("Up a screen  Page Up")
                        .on_click(cx.listener(|r, _, _, cx| {
                            r.list.scroll_by(px(-r.viewport.1 * 0.9));
                            cx.notify()
                        }))
                        .into_any_element(),
                    read,
                    nav_button("next-screen", "chevron-right", st)
                        .tip("Down a screen  Page Down")
                        .on_click(cx.listener(|r, _, _, cx| {
                            r.list.scroll_by(px(r.viewport.1 * 0.9));
                            cx.notify()
                        }))
                        .into_any_element(),
                ],
                PageNav::Counter => vec![read],
                // The track comes first here: room before it, so the knob
                // at 0 % (it sits half past the track's start) isn't
                // against the dock's edge.
                _ => vec![
                    div()
                        .pl(px(10.0))
                        .pr(px(4.0))
                        .child(self.track_element(st, cx))
                        .into_any_element(),
                    read,
                ],
            });
        }
        let field = self.page_field(st, window, cx);
        Some(match st.page_nav {
            PageNav::Scrubber => vec![
                field,
                self.track_element(st, cx),
                div().child(format!("{count}")).into_any_element(),
            ],
            PageNav::Stepper => vec![
                nav_button("prev-page", "chevron-left", st)
                    .tip("Previous page  Left")
                    .on_click(cx.listener(|r, _, _, cx| r.prev_page(cx)))
                    .into_any_element(),
                field,
                div().child(format!("of {count}")).into_any_element(),
                nav_button("next-page", "chevron-right", st)
                    .tip("Next page  Right")
                    .on_click(cx.listener(|r, _, _, cx| r.next_page(cx)))
                    .into_any_element(),
            ],
            PageNav::Counter => vec![field, div().child(format!("/ {count}")).into_any_element()],
            PageNav::Hidden => {
                self.page_edit.as_ref()?;
                vec![
                    div().child("Go to page").into_any_element(),
                    field,
                    div().child(format!("of {count}")).into_any_element(),
                ]
            }
        })
    }

    /// The page navigator chosen in Settings (DESIGN.md § Scrubber), as its own
    /// floating pill. With the dock at the bottom it lives in the dock instead.
    fn page_nav(&self, st: &Style, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        // At the bottom the navigator is part of the dock, unless minimal mode
        // hides the dock but keeps the navigator.
        let in_dock = st.dock == DockAt::Bottom && st.shows_dock();
        if self.status != Status::Open || in_dock || !st.shows_page_nav() {
            return None;
        }
        let parts = self.nav_parts(st, window, cx)?;
        let corner = st.page_nav == PageNav::Counter;
        let body = div()
            .flex()
            .items_center()
            .gap(px(if corner { 4.0 } else { 10.0 }))
            .h(px(if corner { 30.0 } else { 36.0 }))
            .px(px(if corner { 6.0 } else { 12.0 }))
            // An arrow here, not the page's text cursor beneath.
            .occlude()
            .cursor_default()
            .rounded_full()
            .bg(st.c(|c| c.raised))
            .shadow(st.float())
            .text_size(px(12.0))
            .text_color(st.c(|c| c.muted))
            .children(parts);
        let body = motion::enter(
            body.relative(),
            ("page-nav", st.page_nav as usize),
            st.animations,
            motion::From::Below(8.0),
            motion::BASE,
            std::time::Duration::ZERO,
        );
        let bar = if self.status_bar_shown(st) {
            info::BAR_H
        } else {
            0.0
        };
        let place = div().absolute().bottom(px(18.0 + bar));
        Some(
            if corner {
                place.right(px(22.0)).child(body)
            } else {
                // Editing Markdown: centred on the preview, off the source.
                dock::over_preview(place, self.is_editing() && !self.is_code())
                    .right_0()
                    .flex()
                    .justify_center()
                    .child(body)
            }
            .into_any_element(),
        )
    }

    /// The current page as a field: click it (or Ctrl+G) and type a number.
    /// Enter goes there; Escape or clicking away cancels.
    fn page_field(&self, st: &Style, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let editing = self.page_edit.is_some();
        let focused = self.page_focus.is_focused(window);
        let typed = self.page_edit.clone().unwrap_or_default();
        let current = self.page_label(self.current_page(), st);
        div()
            .id("page-field")
            .key_context(PAGE_FIELD)
            .track_focus(&self.page_focus)
            .on_action(cx.listener(|r, _: &ConfirmPage, window, cx| r.confirm_page(window, cx)))
            .on_action(cx.listener(|r, _: &CancelPage, window, cx| r.cancel_page(window, cx)))
            .on_key_down(cx.listener(Self::on_key_page))
            .on_click(cx.listener(|r, _, window, cx| {
                if r.page_edit.is_none() {
                    r.edit_page(window, cx);
                }
            }))
            .min_w(px(40.0))
            .h(px(24.0))
            .px(px(8.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(7.0))
            .text_size(px(12.0))
            .text_color(st.c(|c| c.text))
            .cursor_text()
            .border_1()
            .border_color(if editing && focused {
                st.c(|c| c.accent)
            } else {
                st.ca(|c| c.line, 0.0)
            })
            .when(editing, |d| d.bg(st.c(|c| c.hover)).shadow(st.well()))
            .when(!editing, |d| d.hover(|d| d.bg(st.hover_bg())))
            .tip("Go to page  Ctrl+G")
            .child(if editing {
                div()
                    .flex()
                    .items_center()
                    .child(if typed.is_empty() {
                        div().text_color(st.c(|c| c.faint)).child(current)
                    } else {
                        div().child(typed)
                    })
                    // Caret.
                    .child(
                        div()
                            .ml(px(1.0))
                            .w(px(1.0))
                            .h(px(14.0))
                            .bg(st.c(|c| c.accent)),
                    )
            } else {
                div().child(current)
            })
            .into_any_element()
    }

    /// The scrubber track: a well with the reading position. Click to jump,
    /// drag to scrub.
    fn track_element(&self, st: &Style, cx: &mut Context<Self>) -> AnyElement {
        let fraction = self.scroll_fraction().0;
        // Shorter in a narrow reading area, so the dock fits without scrolling.
        let vw = self.viewport.0;
        let track_w = if vw > 0.0 && vw < 820.0 {
            if vw < 520.0 {
                (vw - 330.0).clamp(60.0, 100.0)
            } else {
                (vw - 470.0).clamp(100.0, 220.0)
            }
        } else {
            220.0
        };
        let cell = self.track.clone();
        div()
            .id("track")
            .relative()
            .w(px(track_w))
            .h(px(20.0))
            .flex()
            .items_center()
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|r, e: &MouseDownEvent, _, cx| {
                    r.dragging = true;
                    r.seek_x(e.position.x, cx);
                    cx.stop_propagation();
                }),
            )
            .child(
                canvas(move |bounds, _, _| cell.set(Some(bounds)), {
                    // A drag that starts on the track follows the pointer
                    // anywhere in the window: the dock floats over the pages,
                    // so the page area never saw the pointer move over it
                    // and a drag did nothing (only clicks jumped).
                    let this = cx.entity().downgrade();
                    move |_, _, window, _| {
                        let reader = this.clone();
                        window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx: &mut App| {
                            if phase != gpui::DispatchPhase::Bubble {
                                return;
                            }
                            let Some(r) = reader.upgrade() else { return };
                            if !r.read(cx).dragging {
                                return;
                            }
                            r.update(cx, |r, cx| {
                                if e.pressed_button == Some(MouseButton::Left) {
                                    r.seek_x(e.position.x, cx);
                                } else {
                                    r.dragging = false;
                                    r.finish_scrub(cx);
                                }
                            });
                        });
                        let reader = this.clone();
                        window.on_mouse_event(
                            move |_: &gpui::MouseUpEvent, phase, _, cx: &mut App| {
                                if phase != gpui::DispatchPhase::Bubble {
                                    return;
                                }
                                if let Some(r) = reader.upgrade()
                                    && r.read(cx).dragging
                                {
                                    r.update(cx, |r, cx| {
                                        r.dragging = false;
                                        r.finish_scrub(cx);
                                    });
                                }
                            },
                        );
                    }
                })
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(6.0))
                    .rounded_full()
                    .bg(st.c(|c| c.hover))
                    .shadow(st.well())
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top_0()
                            .bottom_0()
                            .w(px(track_w * fraction))
                            .rounded_full()
                            .bg(st.c(|c| c.accent)),
                    )
                    .child(
                        div()
                            .absolute()
                            .top(px(-4.0))
                            .left(px(track_w * fraction - 7.0))
                            .size(px(14.0))
                            .rounded_full()
                            .bg(st.c(|c| c.text))
                            .shadow(st.elev()),
                    ),
            )
            .into_any_element()
    }
}

fn nav_button(id: &'static str, name: &str, st: &Style) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .size(px(26.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .hover(|d| d.bg(st.hover_bg()))
        .child(
            svg()
                .path(icon(name))
                .size(px(15.0))
                .text_color(st.c(|c| c.muted)),
        )
}

/// Encode a rendered page (BGRA) as PNG.
pub fn png_from_bgra(width: u32, height: u32, mut bgra: Vec<u8>) -> Option<Vec<u8>> {
    for px in bgra.as_chunks_mut::<4>().0 {
        px.swap(0, 2);
    }
    let mut out = Vec::new();
    image::ImageEncoder::write_image(
        image::codecs::png::PngEncoder::new(&mut out),
        &bgra,
        width,
        height,
        image::ExtendedColorType::Rgba8,
    )
    .ok()?;
    Some(out)
}

/// A typed page label ("iv", "A-3") as a page index: the first page whose
/// label is the same, ignoring case.
fn parse_label(text: &str, labels: Option<&[String]>) -> Option<usize> {
    let text = text.trim();
    labels?
        .iter()
        .position(|l| !text.is_empty() && l.trim().eq_ignore_ascii_case(text))
}

/// A typed page number (1-based) as a page index, clamped to the document.
fn parse_page(text: &str, count: usize) -> Option<usize> {
    let n: usize = text.trim().parse().ok()?;
    (n >= 1 && count > 0).then(|| (n - 1).min(count - 1))
}

/// Create a reader for `path` in its own entity.
pub fn open_reader(
    path: PathBuf,
    engine: Arc<dyn DocEngine>,
    library: Arc<dyn Library>,
    counts: bool,
    window: &mut Window,
    cx: &mut App,
) -> Entity<Reader> {
    cx.new(|cx| Reader::new(path, engine, library, counts, window, cx))
}

/// A code token's colour with the current code palette (Settings previews).
pub fn code_color(st: &Style, kind: kitab_md::TokenKind) -> gpui::Hsla {
    markdown::token_color(st, kind)
}

/// Files Kitab reads as Markdown.
/// Round `el`'s corners, but not those at the spine of a spread: the left
/// page keeps its left corners round, the right page its right ones.
fn round_outer<E: Styled>(el: E, radius: Pixels, side: Option<bool>) -> E {
    match side {
        None => el.rounded(radius),
        Some(true) => el.rounded_tl(radius).rounded_bl(radius),
        Some(false) => el.rounded_tr(radius).rounded_br(radius),
    }
}

/// A key that starts editing a text book: a printable character with no
/// Ctrl, Alt or Cmd, and not one of the reader's own one-key shortcuts
/// (j, k, n, p, h, /, space…), which keep working.
fn starts_typing(k: &gpui::Keystroke) -> bool {
    let m = &k.modifiers;
    if m.control || m.alt || m.platform || m.function {
        return false;
    }
    let Some(ch) = k.key_char.as_deref() else {
        return false;
    };
    let mut chars = ch.chars();
    let (Some(c), None) = (chars.next(), chars.next()) else {
        return false;
    };
    !c.is_control()
        && !c.is_whitespace()
        && !matches!(k.key.as_str(), "j" | "k" | "n" | "p" | "h" | "/")
}

/// The language of a data file that opens straight into the editor
/// (`.json`, `.ini`, `.env`, `.log`…). A `.txt` opens as a book.
pub fn code_lang(path: &std::path::Path) -> Option<kitab_md::code::Lang> {
    let book = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("txt"));
    kitab_md::code::Lang::from_path(path).filter(|_| !book)
}

/// Whether the file opens in Kitab's own flowing reader: Markdown, or
/// AsciiDoc ([`kitab_md::Syntax`] picks the parser).
pub fn is_markdown_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .is_some_and(|e| {
            matches!(
                e.as_str(),
                "md" | "markdown" | "mdown" | "mkd" | "mkdn" | "mdx"
            ) || kitab_md::ASCIIDOC_EXTENSIONS.contains(&e.as_str())
        })
}

#[cfg(test)]
mod render_wake_tests {
    use super::{PageKey, RenderRetries, RenderWake};
    use std::time::{Duration, Instant};

    fn key(page: u32) -> PageKey {
        PageKey {
            page,
            scale_key: 1000,
            rotation: 0,
        }
    }

    #[test]
    fn earlier_deadline_replaces_later_without_being_postponed() {
        let now = Instant::now();
        let mut wake = RenderWake::default();
        let late = wake.arm(now, Duration::from_secs(1)).unwrap();
        let early = wake.arm(now, Duration::from_millis(50)).unwrap();
        assert_ne!(early, late);
        assert_eq!(wake.arm(now, Duration::from_millis(100)), None);
        assert_eq!(wake.arm(now, Duration::from_millis(50)), None);
        assert!(!wake.fired(late));
        assert!(wake.fired(early));
        assert!(!wake.fired(early));
    }

    #[test]
    fn old_callback_cannot_clear_new_timer_after_early_wake() {
        let now = Instant::now();
        let mut wake = RenderWake::default();
        let old = wake.arm(now, Duration::from_secs(1)).unwrap();
        let early = wake.arm(now, Duration::from_millis(50)).unwrap();
        assert!(wake.fired(early));
        let new = wake
            .arm(now + Duration::from_millis(50), Duration::from_secs(2))
            .unwrap();
        assert!(!wake.fired(old));
        assert_eq!(wake.pending, Some((now + Duration::from_millis(2050), new)));
        assert!(wake.fired(new));
    }

    #[test]
    fn empty_or_error_retry_survives_unrelated_redraw_and_wakes_when_due() {
        let now = Instant::now();
        let mut retries = RenderRetries::default();
        let mut wake = RenderWake::default();
        // Both Ok(None) and Err take this failure path after removing pending.
        let delay = retries.failed(1, key(272), now, true).unwrap();
        assert_eq!(delay, Duration::from_millis(50));
        let token = wake.arm(now, delay).unwrap();
        assert_eq!(retries.remaining(1, &key(272), now), Some(delay));
        assert_eq!(retries.remaining(1, &key(273), now), None);
        let redraw = now + Duration::from_millis(20);
        let remaining = retries.remaining(1, &key(272), redraw).unwrap();
        assert_eq!(remaining, Duration::from_millis(30));
        assert_eq!(wake.arm(redraw, remaining), None);
        assert!(wake.fired(token));
        assert_eq!(retries.remaining(1, &key(272), now + delay), None);
    }

    #[test]
    fn retry_backoff_is_capped_and_resets_for_new_demand_or_generation() {
        let mut now = Instant::now();
        let mut retries = RenderRetries::default();
        for millis in [50, 100, 200, 400, 800, 1000, 1000] {
            let delay = retries.failed(1, key(272), now, true).unwrap();
            assert_eq!(delay, Duration::from_millis(millis));
            now += delay;
        }
        assert_eq!(retries.failed(1, key(272), now, false), None);
        assert!(retries.entries.is_empty());
        assert_eq!(
            retries.failed(1, key(272), now, true),
            Some(Duration::from_millis(50))
        );
        assert_eq!(retries.remaining(2, &key(272), now), None);
        assert!(retries.entries.is_empty());
        assert_eq!(
            retries.failed(2, key(272), now, true),
            Some(Duration::from_millis(50))
        );
    }
}

#[cfg(test)]
mod page_field_tests {
    use super::parse_page;

    #[test]
    fn page_numbers_are_one_based_and_clamped() {
        assert_eq!(parse_page("1", 40), Some(0));
        assert_eq!(parse_page(" 12 ", 40), Some(11));
        assert_eq!(parse_page("999", 40), Some(39));
        assert_eq!(parse_page("0", 40), None);
        assert_eq!(parse_page("", 40), None);
        assert_eq!(parse_page("3", 0), None);
    }
}

/// Whether an arrow key moves forward through the book.
fn page_arrow_goes_forward(right: bool, right_to_left: bool) -> bool {
    right != right_to_left
}

#[cfg(test)]
mod glide_pace_tests {
    use super::GlidePace;

    /// Frames built a little early or late around a 160 Hz beat (as
    /// measured while scrolling: 7.8 ms, then 4.5 ms, ...).
    fn jittery(n: usize) -> Vec<f32> {
        let p = 1.0 / 160.0;
        (0..n)
            .map(|i| p + [0.0015, -0.0015, 0.0008, -0.0008, 0.0][i % 5])
            .collect()
    }

    #[test]
    fn it_learns_the_screen_and_steps_whole_frames_of_it() {
        let mut pace = GlidePace::default();
        for raw in jittery(60) {
            pace.step_time(Some(raw));
        }
        assert!(
            (pace.period - 1.0 / 160.0).abs() < 0.0003,
            "{}",
            pace.period
        );
        // Learned, every frame steps the same time however early or late it
        // was built: the motion keeps to the screen's beat.
        let steps: Vec<f32> = jittery(10)
            .into_iter()
            .map(|raw| pace.step_time(Some(raw)))
            .collect();
        let (lo, hi) = steps
            .iter()
            .fold((f32::MAX, 0.0f32), |(lo, hi), s| (lo.min(*s), hi.max(*s)));
        assert!(hi - lo < 0.0003, "{steps:?}");
        // A missed frame counts as two.
        let two = pace.step_time(Some(2.0 / 160.0 + 0.001));
        assert!((two - 2.0 / 160.0).abs() < 0.0005, "{two}");
    }

    #[test]
    fn it_settles_on_a_fast_screen_within_a_few_frames() {
        // From the 60 Hz guess: the first jittery 160 Hz frames put it close.
        let mut pace = GlidePace::default();
        for raw in jittery(3) {
            pace.step_time(Some(raw));
        }
        let off = (pace.period * 160.0 - 1.0).abs();
        assert!(off < 0.15, "{}", pace.period);
        // At 60 frames a second on a 160 Hz screen (every third frame).
        let mut pace = GlidePace::default();
        for _ in 0..5 {
            pace.step_time(Some(3.0 / 160.0));
        }
        let step = pace.step_time(Some(3.0 / 160.0 + 0.0008));
        assert!((step - 3.0 / 160.0).abs() < 0.001, "{step}");
    }

    #[test]
    fn the_first_step_is_one_frame() {
        let mut pace = GlidePace {
            period: 1.0 / 160.0,
            ..GlidePace::default()
        };
        assert_eq!(pace.step_time(None), 1.0 / 160.0);
        // A long pause (the window was hidden) is capped, not a jump.
        assert!(pace.step_time(Some(5.0)) <= 0.05);
    }
}

#[cfg(test)]
mod arrow_tests {
    #[test]
    fn arrows_follow_the_reading_direction() {
        use super::page_arrow_goes_forward as forward;
        assert!(forward(true, false) && !forward(false, false));
        // Right to left: the left arrow is the next page.
        assert!(forward(false, true) && !forward(true, true));
    }
}

#[cfg(test)]
mod open_mark_tests {
    use super::OpenMark;

    #[test]
    fn a_new_tab_marks_its_first_open_but_not_later_reloads() {
        let mut mark = OpenMark::new(true);
        assert!(mark.opening());
        assert!(!mark.opened(true));
        assert!(!mark.opening());
        assert!(!mark.opened(false));
        assert!(!mark.activate(true));
    }

    #[test]
    fn a_restored_tab_waits_for_the_user_to_turn_to_it() {
        let mut mark = OpenMark::new(false);
        assert!(!mark.opening());
        assert!(!mark.opened(false));
        assert!(mark.activate(true));
        assert!(!mark.activate(true));
        assert!(!mark.opening());
        assert!(!mark.opened(false));
    }

    #[test]
    fn activation_while_restoring_marks_the_document_after_it_opens() {
        let mut mark = OpenMark::new(false);
        let marked = mark.opening();
        assert!(!marked);
        assert!(!mark.activate(false));
        assert!(mark.opened(marked));
        assert!(!mark.opened(false));
    }

    #[test]
    fn activation_during_a_new_open_does_not_mark_twice() {
        let mut mark = OpenMark::new(true);
        let marked = mark.opening();
        assert!(marked);
        assert!(!mark.activate(false));
        assert!(!mark.opened(marked));
    }
}

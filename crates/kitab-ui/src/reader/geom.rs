// SPDX-License-Identifier: AGPL-3.0-or-later

//! Page points ↔ logical pixels on a page sheet, for find hits, links and text
//! selection. Page points come from the engine with the page's own /Rotate
//! applied; `rotation` is the reader's extra rotation, clockwise, the same
//! transform the renderer uses (rotate, then move back to the origin).

use kitab_core::{RectPt, SizePt};

/// A point in page points → pixels from the sheet's top-left.
pub fn point_to_view(x: f32, y: f32, page: SizePt, rotation: u16) -> (f32, f32) {
    match rotation % 360 {
        90 => (page.h - y, x),
        180 => (page.w - x, page.h - y),
        270 => (y, page.w - x),
        _ => (x, y),
    }
}

/// A rectangle in page points (of an unrotated page of size `page`) → a
/// rectangle in logical pixels on the sheet at `ppt` pixels per point.
pub fn rect_to_view(r: RectPt, page: SizePt, rotation: u16, ppt: f32) -> RectPt {
    let (ax, ay) = point_to_view(r.x, r.y, page, rotation);
    let (bx, by) = point_to_view(r.x + r.w, r.y + r.h, page, rotation);
    RectPt {
        x: ax.min(bx) * ppt,
        y: ay.min(by) * ppt,
        w: (ax - bx).abs() * ppt,
        h: (ay - by).abs() * ppt,
    }
}

/// Pixels from the sheet's top-left → page points.
pub fn view_to_point(u: f32, v: f32, page: SizePt, rotation: u16, ppt: f32) -> (f32, f32) {
    let (u, v) = (u / ppt.max(0.0001), v / ppt.max(0.0001));
    match rotation % 360 {
        90 => (v, page.h - u),
        180 => (page.w - u, page.h - v),
        270 => (page.w - v, u),
        _ => (u, v),
    }
}

/// The page point (points down from the sheet's top) at `centre` px down from
/// the top of the row, for a sheet that starts `pad` px below that.
///
/// The pad is the whole point of this function: a list item is taller than its
/// sheet by the gap above it (and, on the first page, the 36 px strip for the
/// window buttons), so `(offset + viewport/2) / scale` put the zoom anchor above
/// the point the user was looking at by `pad / scale` points.
pub fn point_in_row(centre: f32, pad: f32, px_per_pt: f32) -> f32 {
    (centre - pad) / px_per_pt.max(0.0001)
}

/// The scroll offset inside a row that puts page point `point` at the middle of
/// the window, clamped so the row cannot be scrolled past its ends.
///
/// The inverse of [`point_in_row`] for `centre = offset + viewport / 2`, pad and
/// row height included.
pub fn offset_for_point(
    point: f32,
    viewport: f32,
    pad: f32,
    px_per_pt: f32,
    row_height: f32,
) -> f32 {
    let offset = pad + point * px_per_pt - viewport * 0.5;
    offset.clamp(0.0, (row_height - viewport).max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: SizePt = SizePt { w: 600.0, h: 800.0 };

    #[test]
    fn unrotated_scales() {
        let r = rect_to_view(
            RectPt {
                x: 10.0,
                y: 20.0,
                w: 30.0,
                h: 40.0,
            },
            PAGE,
            0,
            2.0,
        );
        assert_eq!(
            r,
            RectPt {
                x: 20.0,
                y: 40.0,
                w: 60.0,
                h: 80.0
            }
        );
    }

    #[test]
    fn quarter_turn_moves_the_top_left_to_the_top_right() {
        // A box at the page's top-left ends up at the top-right after 90° clockwise.
        let r = rect_to_view(
            RectPt {
                x: 0.0,
                y: 0.0,
                w: 100.0,
                h: 50.0,
            },
            PAGE,
            90,
            1.0,
        );
        assert_eq!(
            r,
            RectPt {
                x: 750.0,
                y: 0.0,
                w: 50.0,
                h: 100.0
            }
        );
    }

    #[test]
    fn points_round_trip_at_every_rotation() {
        for rotation in [0, 90, 180, 270] {
            let r = rect_to_view(
                RectPt {
                    x: 123.0,
                    y: 456.0,
                    w: 0.0,
                    h: 0.0,
                },
                PAGE,
                rotation,
                1.5,
            );
            let (x, y) = view_to_point(r.x, r.y, PAGE, rotation, 1.5);
            assert!(
                (x - 123.0).abs() < 0.01 && (y - 456.0).abs() < 0.01,
                "{rotation}°"
            );
        }
    }

    #[test]
    fn the_anchor_counts_the_pad_above_the_sheet() {
        // The first page starts 58 px below its row (22 gap + 36 for the window
        // buttons). At the top of the document the middle of an 800 px window is
        // at page point (400 - 58) / 1.0, not 400: the old math forgot the pad.
        assert!((point_in_row(400.0, 58.0, 1.0) - 342.0).abs() < 0.01);
        // And the way back lands on offset 0, not -58 (which the list clamps to
        // 0 only by accident) or +58 (a visible jump down).
        assert!(offset_for_point(342.0, 800.0, 58.0, 1.0, 1200.0).abs() < 0.01);
    }

    #[test]
    fn a_zoom_keeps_the_same_page_point() {
        // Zooming 2.0 → 3.0 with the same pad: the point at the middle before is
        // the point at the middle after.
        let (pad, viewport) = (11.0, 800.0);
        let point = point_in_row(1500.0 + viewport * 0.5, pad, 2.0);
        let offset = offset_for_point(point, viewport, pad, 3.0, 2000.0 * 3.0 + pad);
        assert!(
            (point_in_row(offset + viewport * 0.5, pad, 3.0) - point).abs() < 0.01,
            "{point}"
        );
        // What the old math gave: the point without the pad, restored without
        // it. The difference is pad * (after/before - 1) = 5.5 px here, and on a
        // big page (pad 58, 0.1 → 6.4 ×) it was hundreds of pixels.
        let old = 950.0 * 3.0 - 400.0;
        assert!(
            (old - offset - 5.5).abs() < 0.01,
            "old error {old} vs {offset}"
        );
    }

    #[test]
    fn offsets_stop_at_the_ends_of_a_short_row() {
        assert_eq!(offset_for_point(0.0, 800.0, 11.0, 3.0, 300.0), 0.0);
        assert_eq!(
            offset_for_point(10_000.0, 800.0, 11.0, 3.0, 300.0),
            0.0,
            "a row shorter than the window cannot scroll"
        );
        assert_eq!(
            offset_for_point(10_000.0, 800.0, 11.0, 1.0, 2000.0),
            1200.0,
            "the bottom of the row, not past it"
        );
    }
}

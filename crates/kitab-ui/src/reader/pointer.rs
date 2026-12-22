// SPDX-License-Identifier: AGPL-3.0-or-later

//! Page cursors use the same character boxes as smart pan/select. Work from the
//! canvas's laid-out bounds so scrolling, zooming and rotation need no mouse move.

use super::Reader;
use super::geom::view_to_point;
use gpui::{
    AnyElement, App, Bounds, Context, CursorStyle, DispatchPhase, HitboxBehavior, IntoElement,
    MouseButton, MouseMoveEvent, MouseUpEvent, Pixels, Point, Styled, canvas,
};
use kitab_core::{SizePt, TextChar};

#[derive(Clone, Copy)]
pub(super) enum PagePointer {
    PanDrag,
    TextDrag,
    Hand,
    Crosshair,
    Smart,
    Text,
}

impl PagePointer {
    pub(super) fn cursor(self, text: bool) -> CursorStyle {
        match self {
            Self::PanDrag => CursorStyle::ClosedHand,
            Self::TextDrag | Self::Text => CursorStyle::IBeam,
            Self::Hand => CursorStyle::OpenHand,
            Self::Crosshair => CursorStyle::Crosshair,
            Self::Smart if text => CursorStyle::IBeam,
            Self::Smart => CursorStyle::OpenHand,
        }
    }

    fn locked(self) -> bool {
        matches!(self, Self::PanDrag | Self::TextDrag)
    }
}

/// Keep hover and mouse-down on exactly the same text hit rule. Empty gaps
/// between lines and outside character boxes are available for panning.
pub(super) fn text_hit(chars: &[TextChar], x: f32, y: f32) -> bool {
    chars.iter().any(|c| {
        x >= c.rect.x && x <= c.rect.x + c.rect.w && y >= c.rect.y && y <= c.rect.y + c.rect.h
    })
}

fn text_under_pointer(
    chars: &[TextChar],
    bounds: Bounds<Pixels>,
    point: Point<Pixels>,
    page: SizePt,
    rotation: u16,
    ppt: f32,
) -> bool {
    if !bounds.contains(&point) {
        return false;
    }
    let (x, y) = view_to_point(
        f32::from(point.x - bounds.origin.x),
        f32::from(point.y - bounds.origin.y),
        page,
        rotation,
        ppt,
    );
    text_hit(chars, x, y)
}

impl Reader {
    pub(super) fn page_pointer(&self, smart: bool) -> PagePointer {
        if self.hand_drag.is_some() {
            PagePointer::PanDrag
        } else if self.select.dragging {
            PagePointer::TextDrag
        } else if self.hand_on() {
            PagePointer::Hand
        } else if self.placing || self.markup.open && self.markup.tool.is_some() {
            PagePointer::Crosshair
        } else if smart {
            PagePointer::Smart
        } else {
            PagePointer::Text
        }
    }

    pub(super) fn page_cursor_layer(
        &self,
        ix: usize,
        ppt: f32,
        smart: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mode = self.page_pointer(smart);
        let page_ix = ix as u32;
        let chars = self.layers.chars.get(&page_ix).cloned().unwrap_or_default();
        let need_chars = smart
            && !self.layers.chars.contains_key(&page_ix)
            && !self.layers.chars_pending.contains(&page_ix);
        let reader = cx.weak_entity();
        let (page, rotation) = (self.raw_page_size(ix), self.rotation);
        canvas(
            |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
            move |bounds, hitbox, window, cx| {
                if need_chars && bounds.contains(&window.mouse_position()) {
                    // A new sheet can move under a stationary pointer. Do not
                    // wait for a mouse move to distinguish its text from paper.
                    window.defer(cx, move |_, cx| {
                        let _ = reader.update(cx, |r, cx| r.ensure_chars(page_ix, cx));
                    });
                }
                let cursor_at = move |point| {
                    let text = matches!(mode, PagePointer::Smart)
                        && text_under_pointer(&chars, bounds, point, page, rotation, ppt);
                    mode.cursor(text)
                };
                let cursor = cursor_at(window.mouse_position());
                window.set_cursor_style(cursor, &hitbox);
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, window, _| {
                    if phase == DispatchPhase::Bubble
                        && hitbox.is_hovered(window)
                        && cursor_at(e.position) != cursor
                    {
                        // Redraw only when the operation changes, not per pixel.
                        window.refresh();
                    }
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .into_any_element()
    }

    /// One window listener, even if zooming leaves every sheet outside the
    /// viewport. A floating dock must not swallow the release of a page drag.
    pub(super) fn page_gesture_cursor(&self, cx: &mut Context<Self>) -> AnyElement {
        let mode = self.page_pointer(false);
        let reader = cx.weak_entity();
        canvas(
            |_, _, _| (),
            move |_, _, window, _| {
                if !mode.locked() {
                    return;
                }
                window.set_window_cursor_style(mode.cursor(false));
                let release = reader.clone();
                window.on_mouse_event(move |e: &MouseUpEvent, phase, _, cx: &mut App| {
                    if phase == DispatchPhase::Capture && e.button == MouseButton::Left {
                        let _ = release.update(cx, |r, cx| r.end_page_gesture(cx));
                    }
                });
                // Also recover if the release happened outside our window.
                window.on_mouse_event(move |e: &MouseMoveEvent, phase, _, cx: &mut App| {
                    if phase == DispatchPhase::Capture
                        && e.pressed_button != Some(MouseButton::Left)
                    {
                        let _ = reader.update(cx, |r, cx| r.end_page_gesture(cx));
                    }
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .into_any_element()
    }

    fn end_page_gesture(&mut self, cx: &mut Context<Self>) {
        let panning = self.hand_drag.take().is_some();
        if panning || self.select.dragging {
            self.select_up();
            cx.notify();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::geom::{point_to_view, rect_to_view};
    use super::*;
    use gpui::{point, px, size};
    use kitab_core::RectPt;

    fn chars() -> Vec<TextChar> {
        vec![
            TextChar {
                ch: 'a',
                rect: RectPt {
                    x: 20.0,
                    y: 30.0,
                    w: 8.0,
                    h: 12.0,
                },
                line: 0,
                vertical: false,
            },
            TextChar {
                ch: ' ',
                rect: RectPt {
                    x: 28.0,
                    y: 30.0,
                    w: 4.0,
                    h: 12.0,
                },
                line: 0,
                vertical: false,
            },
            TextChar {
                ch: 'b',
                rect: RectPt {
                    x: 32.0,
                    y: 30.0,
                    w: 8.0,
                    h: 12.0,
                },
                line: 0,
                vertical: false,
            },
            TextChar {
                ch: 'c',
                rect: RectPt {
                    x: 20.0,
                    y: 50.0,
                    w: 8.0,
                    h: 12.0,
                },
                line: 1,
                vertical: false,
            },
        ]
    }

    #[test]
    fn smart_hits_letters_and_word_spaces_but_leaves_page_gaps_for_panning() {
        let chars = chars();
        for (x, y) in [(24.0, 36.0), (30.0, 36.0), (36.0, 36.0), (24.0, 56.0)] {
            assert!(text_hit(&chars, x, y), "{x}, {y}");
        }
        for (x, y) in [(10.0, 36.0), (45.0, 36.0), (24.0, 46.0), (24.0, 70.0)] {
            assert!(!text_hit(&chars, x, y), "{x}, {y}");
        }
        assert!(!text_hit(&[], 24.0, 36.0), "image-only pages pan");
    }

    #[test]
    fn laid_out_origin_zoom_and_rotation_preserve_text_and_gap_hits() {
        let chars = chars();
        let page = SizePt { w: 600.0, h: 800.0 };
        for rotation in [0, 90, 180, 270] {
            for ppt in [0.5, 1.25, 3.0] {
                let sheet = rect_to_view(
                    RectPt {
                        x: 0.0,
                        y: 0.0,
                        w: page.w,
                        h: page.h,
                    },
                    page,
                    rotation,
                    ppt,
                );
                // Includes a horizontally panned sheet with its origin off-screen.
                for origin in [point(px(175.0), px(90.0)), point(px(-260.0), px(-180.0))] {
                    let bounds = Bounds::new(origin, size(px(sheet.w), px(sheet.h)));
                    for (x, y, hit) in [(24.0, 36.0, true), (30.0, 36.0, true), (24.0, 46.0, false)]
                    {
                        let (u, v) = point_to_view(x, y, page, rotation);
                        let at = origin + point(px(u * ppt), px(v * ppt));
                        assert_eq!(
                            text_under_pointer(&chars, bounds, at, page, rotation, ppt),
                            hit,
                            "rotation={rotation} ppt={ppt} at={at:?}"
                        );
                    }
                    assert!(!text_under_pointer(
                        &chars,
                        bounds,
                        origin - point(px(1.0), px(1.0)),
                        page,
                        rotation,
                        ppt
                    ));
                }
            }
        }
    }

    #[test]
    fn gestures_keep_their_operation_across_text_gaps_and_links() {
        for text in [false, true] {
            assert_eq!(PagePointer::PanDrag.cursor(text), CursorStyle::ClosedHand);
            assert_eq!(PagePointer::TextDrag.cursor(text), CursorStyle::IBeam);
        }
        assert!(PagePointer::PanDrag.locked());
        assert!(PagePointer::TextDrag.locked());
        assert!(!PagePointer::Smart.locked());
        assert_eq!(PagePointer::Smart.cursor(false), CursorStyle::OpenHand);
        assert_eq!(PagePointer::Smart.cursor(true), CursorStyle::IBeam);
        assert_eq!(PagePointer::Hand.cursor(true), CursorStyle::OpenHand);
        assert_eq!(PagePointer::Crosshair.cursor(true), CursorStyle::Crosshair);
        assert_eq!(PagePointer::Text.cursor(false), CursorStyle::IBeam);
    }
}

// SPDX-License-Identifier: AGPL-3.0-or-later

//! Where the reader is in the document, as a fraction, for the dock's
//! scrubber and the scroll bar on the right (Settings › Reading › Scroll
//! bar). Both move continuously with the pointer instead of jumping a whole
//! page, so a short document (two pages) scrubs as smoothly as a long one.

use super::{GAP, Reader};
use crate::motion;
use crate::style::Style;
use gpui::{
    AnyElement, Bounds, Context, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    ParentElement, Pixels, StatefulInteractiveElement, Styled, canvas, div, point, px,
};
use gpui::{ListOffset, prelude::FluentBuilder};
use std::cell::Cell;
use std::time::{Duration, Instant};

/// The thumb is never shorter than this, in pixels.
const MIN_THUMB: f32 = 28.0;

/// Give a cold page a chance to finish while the thumb crosses several pages
/// per frame. Pointer feedback is immediate and mouse-up always flushes.
#[derive(Default)]
pub(super) struct Scrub {
    last: Option<Instant>,
    pending: Option<f32>,
}

impl Scrub {
    fn defer(&mut self, fraction: f32, now: Instant, holding: bool) -> Option<Duration> {
        if holding
            && let Some(last) = self.last
            && let Some(wait) = (last + Duration::from_millis(115)).checked_duration_since(now)
        {
            self.pending = Some(fraction);
            return Some(wait);
        }
        self.pending = None;
        self.last = Some(now);
        None
    }
}

/// The horizontal thumb's width and its left edge in a track `width` wide, for
/// a page overhanging the window by `over` on each side, drawn at `pan_x`
/// (-`over` shows the left edge, `over` the right).
fn hbar_thumb_at(width: f32, viewport: f32, over: f32, pan_x: f32) -> (f32, f32) {
    if width <= 0.0 || over <= 0.0 {
        return (width.max(0.0), 0.0);
    }
    let thumb =
        (width * viewport.max(0.0) / (viewport + 2.0 * over)).clamp(MIN_THUMB.min(width), width);
    let travel = (width - thumb).max(0.0);
    let left = (travel * ((pan_x + over) / (2.0 * over))).clamp(0.0, travel);
    (thumb, left)
}

#[cfg(test)]
mod tests {
    use super::hbar_thumb_at;

    #[test]
    fn cold_scrub_coalesces_to_latest_and_never_starves() {
        let mut s = super::Scrub::default();
        let t = super::Instant::now();
        assert!(s.defer(0.1, t, false).is_none());
        assert!(s.defer(0.4, t, true).is_some());
        assert!(s.defer(0.6, t, true).is_some());
        assert_eq!(s.pending, Some(0.6));
        assert!(
            s.defer(0.8, t + super::Duration::from_millis(116), true)
                .is_none()
        );
        assert_eq!(s.pending, None);
        assert!(
            s.defer(0.9, t + super::Duration::from_millis(117), false)
                .is_none()
        );
    }

    #[test]
    fn the_horizontal_thumb_shrinks_with_the_overhang_and_stops_at_its_ends() {
        // Half the page is hidden: the thumb is half the track, and moves
        // from the left end to the right one with the pages.
        let (thumb, left) = hbar_thumb_at(1000.0, 800.0, 200.0, 0.0);
        assert!((thumb - 1000.0 * 800.0 / 1200.0).abs() < 0.01, "{thumb}");
        assert!((left - (1000.0 - thumb) / 2.0).abs() < 0.01, "{left}");
        let (_, at_left) = hbar_thumb_at(1000.0, 800.0, 200.0, -200.0);
        assert!(at_left.abs() < 0.01, "{at_left}");
        let (_, at_right) = hbar_thumb_at(1000.0, 800.0, 200.0, 200.0);
        assert!((at_right - (1000.0 - thumb)).abs() < 0.01, "{at_right}");
        // A longer page is a shorter thumb, but never shorter than the rule.
        let (long, _) = hbar_thumb_at(1000.0, 200.0, 20_000.0, 0.0);
        assert!((long - 28.0).abs() < 0.01, "{long}");
        // No overhang (a page that fits): the whole track counts as the thumb.
        assert_eq!(hbar_thumb_at(1000.0, 800.0, 0.0, 0.0), (1000.0, 0.0));
    }
}

/// A fading scroll bar stays this long after the pages stop moving.
const SHOW_FOR: Duration = Duration::from_millis(1000);
/// Then fades out over this long.
const FADE_FOR: Duration = Duration::from_millis(400);

/// The scroll bar that shows only while the pages move (GitHub #22). Cells:
/// the bar is drawn from `&self`.
#[derive(Default)]
pub(super) struct BarFade {
    /// Where the pages were when last drawn, as a fraction.
    seen: Cell<f32>,
    /// When they last moved.
    moved: Cell<Option<Instant>>,
    /// A frame is asked for when the bar should start to fade.
    timer: Cell<bool>,
    /// Shown last frame.
    shown: Cell<bool>,
    /// Bumped each time it fades, so the fade plays every time.
    serial: Cell<u64>,
    /// The pointer is on it: it stays.
    pub hover: Cell<bool>,
}

impl Reader {
    /// Page `ix`'s height in the list: its sheet and the gaps around it.
    fn item_h(&self, ix: usize) -> f32 {
        (self.sheet_top_pad(ix) + self.page_size(ix).h * self.px_per_pt(ix) + GAP / 2.0).max(1.0)
    }

    /// The furthest the list scrolls, in pages (2.4 = 40 % into page 3):
    /// the last page's bottom at the bottom of the view.
    fn max_pos(&self) -> f32 {
        let mut room = self.viewport.1.max(1.0);
        for ix in (0..self.page_count()).rev() {
            let h = self.item_h(ix);
            if room <= h {
                return ix as f32 + (h - room) / h;
            }
            room -= h;
        }
        0.0
    }

    /// How far through the document the view is (0 at the top, 1 at the
    /// end) and how much of it is on screen (0–1].
    pub(super) fn scroll_fraction(&self) -> (f32, f32) {
        let vh = self.viewport.1.max(1.0);
        if self.md.is_some() {
            let max = f32::from(self.list.max_offset_for_scrollbar().height);
            let at = -f32::from(self.list.scroll_px_offset_for_scrollbar().y);
            if max <= 0.5 {
                return (0.0, 1.0);
            }
            return (
                (at / max).clamp(0.0, 1.0),
                (vh / (max + vh)).clamp(0.0, 1.0),
            );
        }
        let n = self.page_count();
        if n == 0 {
            return (0.0, 1.0);
        }
        let max = self.max_pos();
        let top = self.list.logical_scroll_top();
        let ix = top.item_ix.min(n - 1);
        let pos = ix as f32 + f32::from(top.offset_in_item) / self.item_h(ix);
        let total: f32 = (0..n).map(|i| self.item_h(i)).sum();
        let shown = (vh / total).clamp(0.0, 1.0);
        if max <= 0.0 {
            return (0.0, shown);
        }
        (
            self.scrub.pending.unwrap_or((pos / max).clamp(0.0, 1.0)),
            shown,
        )
    }

    /// Scroll to `f` of the way through (0 = top, 1 = end).
    pub(super) fn scroll_to_fraction(&mut self, f: f32, cx: &mut Context<Self>) {
        // Dragging the preview bar is reading, like a wheel: the source keeps
        // its own place until the user touches it.
        cx.emit(super::ReaderEvent::UserNavigation { reading: true });
        let f = f.clamp(0.0, 1.0);
        self.scrolled = true;
        if self.md.is_some() {
            let max = f32::from(self.list.max_offset_for_scrollbar().height);
            self.list
                .set_offset_from_scrollbar(point(px(0.0), px(-f * max)));
            cx.notify();
            return;
        }
        if self.is_pdf() && (self.dragging || self.bar_grab.is_some()) {
            let scheduled = self.scrub.pending.is_some();
            if let Some(wait) = self
                .scrub
                .defer(f, Instant::now(), self.turn.borrow().holding)
            {
                if !scheduled {
                    cx.spawn(async move |reader, cx| {
                        cx.background_executor().timer(wait).await;
                        let _ = reader.update(cx, |r, cx| {
                            if let Some(f) = r.scrub.pending.take() {
                                r.scrub.last = Some(Instant::now());
                                r.apply_fraction(f, cx);
                            }
                        });
                    })
                    .detach();
                }
                cx.notify();
                return;
            }
        }
        self.apply_fraction(f, cx);
    }

    pub(super) fn finish_scrub(&mut self, cx: &mut Context<Self>) {
        if let Some(f) = std::mem::take(&mut self.scrub).pending {
            self.apply_fraction(f, cx);
        }
    }

    fn apply_fraction(&mut self, f: f32, cx: &mut Context<Self>) {
        let n = self.page_count();
        if n == 0 {
            return;
        }
        let pos = f * self.max_pos();
        let ix = (pos.floor() as usize).min(n - 1);
        let offset = (pos - ix as f32) * self.item_h(ix);
        self.list.scroll_to(ListOffset {
            item_ix: ix,
            offset_in_item: px(offset),
        });
        cx.notify();
    }

    /// The bar's thumb: its height and top, in pixels, in a bar `h` tall.
    fn thumb(&self, h: f32) -> (f32, f32) {
        let (at, shown) = self.scroll_fraction();
        let th = (h * shown).clamp(MIN_THUMB.min(h), h);
        (th, (h - th) * at)
    }

    /// Dragging the thumb: the pointer is at window y `y`.
    pub(super) fn bar_drag_to(&mut self, y: Pixels, cx: &mut Context<Self>) {
        let (Some(b), Some(grab)) = (self.bar.get(), self.bar_grab) else {
            return;
        };
        let h = f32::from(b.size.height);
        let (th, _) = self.thumb(h);
        let travel = (h - th).max(1.0);
        let f = (f32::from(y - b.origin.y) - grab) / travel;
        self.scroll_to_fraction(f, cx);
    }

    /// Where the horizontal thumb starts in a track `w` wide: the overhang,
    /// the thumb's width and its left edge, as one calculation for the bar
    /// and its drags.
    fn hbar_thumb(&self, w: f32, over: f32) -> (f32, f32) {
        hbar_thumb_at(w, self.viewport.0, over, self.pan_x)
    }

    /// Drag the horizontal thumb to reveal the overhanging part of a zoomed page.
    pub(super) fn hbar_drag_to(&mut self, x: Pixels, cx: &mut Context<Self>) {
        cx.emit(super::ReaderEvent::UserNavigation { reading: true });
        let (Some(b), Some(grab)) = (self.hbar.get(), self.hbar_grab) else {
            return;
        };
        let over = self.row_overhang(self.row_lead(self.current_page()));
        if over <= 0.0 {
            return;
        }
        let w = f32::from(b.size.width);
        let (thumb, _) = self.hbar_thumb(w, over);
        let travel = (w - thumb).max(1.0);
        let f = (f32::from(x - b.origin.x) - grab) / travel;
        self.pan_x = ((f.clamp(0.0, 1.0) * 2.0 - 1.0) * over).clamp(-over, over);
        self.scrolled = true;
        cx.notify();
    }

    /// A horizontal bar appears only when a page is wider than the viewport.
    pub(super) fn horizontal_scroll_bar(
        &self,
        st: &Style,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        // The bar's bounds are the pointer's hit area: they go stale as soon
        // as it isn't drawn (a press at the bottom would still land on it).
        if !st.scroll_bar || self.md.is_some() || self.page_count() == 0 {
            self.hbar.set(None);
            return None;
        }
        let over = self.row_overhang(self.row_lead(self.current_page()));
        if over <= 0.5 {
            self.hbar.set(None);
            return None;
        }
        let cell = self.hbar.clone();
        let width = self.viewport.0.max(1.0);
        let (thumb, left) = self.hbar_thumb(width, over);
        let dragging = self.hbar_grab.is_some();
        // A page wider than the window is white under the bar, so a thumb
        // tinted from the theme's text alone all but vanishes there: the bar
        // carries a solid track of the window's own colour, and the thumb
        // keeps its weight on top of that.
        let track = st.ca(|c| c.bg, 0.92);
        let color = if dragging {
            st.ca(|c| c.text, 0.75)
        } else {
            st.ca(|c| c.text, 0.55)
        };
        let bar = div()
            .id("horizontal-scroll-bar")
            .absolute()
            .left(px(2.0))
            .right(px(16.0))
            .bottom(px(2.0))
            .h(px(14.0))
            .rounded_full()
            .bg(track)
            .cursor_pointer()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |r, e: &MouseDownEvent, _, cx| {
                    let Some(b) = r.hbar.get() else { return };
                    let w = f32::from(b.size.width);
                    let over = r.row_overhang(r.row_lead(r.current_page()));
                    if over <= 0.0 || w <= 0.0 {
                        return;
                    }
                    // On the thumb: the grab keeps the point under the pointer.
                    // On the track: the thumb's middle jumps to the pointer.
                    let (thumb, start) = r.hbar_thumb(w, over);
                    let at = f32::from(e.position.x - b.origin.x);
                    r.hbar_grab = Some(if at >= start && at <= start + thumb {
                        at - start
                    } else {
                        thumb / 2.0
                    });
                    cx.stop_propagation();
                    r.hbar_drag_to(e.position.x, cx);
                }),
            )
            // The whole 14 px strip is the hit area, thumb or track.
            .child(
                canvas(move |bounds, _, _| cell.set(Some(bounds)), |_, _, _, _| {})
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
            )
            .child(
                div()
                    .absolute()
                    .left(px(left))
                    .top(px(4.0))
                    .w(px(thumb))
                    .h(px(6.0))
                    .rounded_full()
                    .bg(color),
            );
        Some(bar.into_any_element())
    }

    /// The scroll bar along the right edge of the pages, when the document
    /// is longer than the view and the setting is on.
    pub(super) fn scroll_bar(&self, st: &Style, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !st.scroll_bar || self.page_count() == 0 {
            self.bar.set(None);
            return None;
        }
        let (fraction, shown) = self.scroll_fraction();
        if shown >= 0.999 {
            self.bar.set(None);
            return None;
        }
        // Fading: shown while the pages move, the pointer is on it or its
        // thumb is held; then it fades. Faded, it's still there to be found:
        // the pointer on the right edge brings it back.
        let fade = &self.bar_fade;
        let visible = if st.scroll_bar_fade {
            if (fraction - fade.seen.get()).abs() > 1e-4 {
                fade.seen.set(fraction);
                // The first frame only notes where the pages are.
                if fade.shown.get() || fade.moved.get().is_some() || fade.serial.get() > 0 {
                    fade.moved.set(Some(Instant::now()));
                } else {
                    fade.serial.set(1);
                }
            }
            let recent = fade.moved.get().is_some_and(|t| t.elapsed() < SHOW_FOR);
            if recent && !fade.timer.get() {
                fade.timer.set(true);
                let wait =
                    SHOW_FOR.saturating_sub(fade.moved.get().map_or(SHOW_FOR, |t| t.elapsed()));
                let timer = cx
                    .background_executor()
                    .timer(wait + Duration::from_millis(20));
                cx.spawn(async move |this, cx| {
                    timer.await;
                    let _ = this.update(cx, |r, cx| {
                        r.bar_fade.timer.set(false);
                        cx.notify();
                    });
                })
                .detach();
            }
            recent || fade.hover.get() || self.bar_grab.is_some()
        } else {
            true
        };
        let was_shown = fade.shown.replace(visible);
        if was_shown && !visible {
            fade.serial.set(fade.serial.get() + 1);
        }
        let cell = self.bar.clone();
        let h = self
            .bar
            .get()
            .map_or(0.0, |b: Bounds<Pixels>| f32::from(b.size.height));
        let (th, top) = self.thumb(h);
        let dragging = self.bar_grab.is_some();
        let thumb_color = if dragging {
            st.ca(|c| c.text, 0.45)
        } else {
            st.ca(|c| c.text, 0.22)
        };
        let hover_color = st.ca(|c| c.text, 0.38);
        let bar = div()
            .id("scroll-bar")
            .absolute()
            .top(px(self.top_inset + 4.0))
            .bottom(px(4.0))
            .right(px(2.0))
            .w(px(12.0))
            .group("scroll-bar")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |r, e: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    let Some(b) = r.bar.get() else { return };
                    let bh = f32::from(b.size.height);
                    let (th, top) = r.thumb(bh);
                    let y = f32::from(e.position.y - b.origin.y);
                    // On the thumb: keep the grab point under the pointer.
                    // Beside it: the thumb's middle jumps to the pointer.
                    r.bar_grab = Some(if y >= top && y <= top + th {
                        y - top
                    } else {
                        th / 2.0
                    });
                    r.bar_drag_to(e.position.y, cx);
                }),
            )
            .child(
                canvas(move |bounds, _, _| cell.set(Some(bounds)), |_, _, _, _| {})
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
            )
            .child(
                div()
                    .absolute()
                    .right(px(2.0))
                    .top(px(top))
                    .h(px(th))
                    .w(px(6.0))
                    .rounded_full()
                    .bg(thumb_color)
                    .when(!dragging, |d| {
                        d.group_hover("scroll-bar", move |d| d.bg(hover_color))
                    }),
            )
            .when(st.scroll_bar_fade, |d| {
                d.on_hover(cx.listener(|r, over: &bool, _, cx| {
                    r.bar_fade.hover.set(*over);
                    cx.notify();
                }))
            });
        Some(if visible {
            bar.into_any_element()
        } else if !st.animations {
            bar.opacity(0.0).into_any_element()
        } else {
            motion::exit(
                bar,
                gpui::ElementId::NamedInteger("scroll-bar-out".into(), fade.serial.get()),
                motion::From::Fade,
                FADE_FOR,
            )
        })
    }
}

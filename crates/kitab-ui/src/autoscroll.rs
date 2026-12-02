// SPDX-License-Identifier: AGPL-3.0-or-later

//! Middle-click scrolling, as in a browser: click the wheel and move the
//! pointer above or below the mark to scroll, faster the further away it
//! is; any click ends it. Pressing, dragging and letting go scrolls only
//! while the wheel is held.

use crate::style::Style;
use gpui::{
    AnyElement, IntoElement, ParentElement, Pixels, Point, Styled, anchored, deferred, div, point,
    px, svg,
};
use std::time::Duration;

/// How often Home's list moves while scrolling (about a frame). The
/// reader moves at every frame instead, by [`STEP_TIME`].
pub const TICK: Duration = Duration::from_millis(16);
/// The time [`AutoScroll::step`]'s pixels are for, in seconds. The reader
/// scrolls at every frame, by the share of a step its frame time is: the
/// speeds it had on its old 16 ms timer, which Windows fired every 28 ms
/// or so (36 steps a second, measured on a screen recording).
pub const STEP_TIME: f32 = 0.028;
/// Pointer travel that doesn't scroll (and that tells a click from a drag).
const DEAD: f32 = 10.0;

pub struct AutoScroll {
    pub anchor: Point<Pixels>,
    pub pointer: Point<Pixels>,
    /// The pointer moved away with the wheel held: letting go ends it.
    pub dragged: bool,
    /// When the reader last moved for it (`None`: not moving).
    pub last: Option<std::time::Instant>,
}

impl AutoScroll {
    pub fn new(at: Point<Pixels>) -> Self {
        Self {
            anchor: at,
            pointer: at,
            dragged: false,
            last: None,
        }
    }

    pub fn moved(&mut self, to: Point<Pixels>, held: bool) {
        self.pointer = to;
        if held
            && ((f32::from(to.y - self.anchor.y)).abs() > DEAD
                || (f32::from(to.x - self.anchor.x)).abs() > DEAD)
        {
            self.dragged = true;
        }
    }

    /// Pixels to scroll this tick (down is positive).
    pub fn step(&self) -> f32 {
        speed(f32::from(self.pointer.y - self.anchor.y))
    }

    /// Pixels to move sideways this tick (right is positive), for pages
    /// zoomed wider than the window.
    pub fn step_x(&self) -> f32 {
        speed(f32::from(self.pointer.x - self.anchor.x))
    }
}

/// Faster the further the pointer is from the mark, past the dead zone.
fn speed(d: f32) -> f32 {
    let far = (d.abs() - DEAD).max(0.0);
    (far.powf(1.25) * 0.05).min(60.0) * d.signum()
}

/// The mark where scrolling started: a small round with up and down arrows.
pub fn mark(at: Point<Pixels>, st: &Style) -> AnyElement {
    deferred(
        anchored()
            .position(point(at.x - px(15.0), at.y - px(15.0)))
            .child(
                div()
                    .size(px(30.0))
                    .rounded_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .bg(st.c(|c| c.raised))
                    .border_1()
                    .border_color(st.c(|c| c.line))
                    .shadow(st.float())
                    .child(
                        svg()
                            .path(crate::icons::icon("chevron-up"))
                            .size(px(11.0))
                            .text_color(st.c(|c| c.muted)),
                    )
                    .child(
                        svg()
                            .path(crate::icons::icon("chevron-down"))
                            .size(px(11.0))
                            .text_color(st.c(|c| c.muted)),
                    ),
            ),
    )
    .with_priority(2)
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_of_frames_scrolls_as_far_as_the_old_timer_did() {
        let mut a = AutoScroll::new(point(px(500.0), px(500.0)));
        a.moved(point(px(500.0), px(700.0)), false);
        let step = a.step();
        assert!(step > 0.0);
        // 160 frames at 160 Hz: each the same share, adding up to the
        // 36 steps a second the timer managed.
        let per_frame = step * (1.0 / 160.0) / STEP_TIME;
        let second = per_frame * 160.0;
        assert!(
            (second - step * 36.0).abs() / (step * 36.0) < 0.01,
            "{second}"
        );
        // And at 60 Hz the same distance in a second.
        let second_60 = step * (1.0 / 60.0) / STEP_TIME * 60.0;
        assert!((second_60 - second).abs() < 0.5);
    }

    #[test]
    fn inside_the_dead_zone_it_stays_still() {
        let mut a = AutoScroll::new(point(px(500.0), px(500.0)));
        a.moved(point(px(505.0), px(508.0)), false);
        assert_eq!((a.step(), a.step_x()), (0.0, 0.0));
    }
}

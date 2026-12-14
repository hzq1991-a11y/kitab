// SPDX-License-Identifier: AGPL-3.0-or-later
//! Hold one complete PDF viewport across a cold page turn. The list continues
//! to navigate and request its real pages. Old images never enter their keys.
use gpui::{Bounds, ContentMask, Corners, Hsla, Pixels, RenderImage, Window};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(super) const HOLD: Duration = Duration::from_millis(350);

struct Sheet {
    bounds: Bounds<Pixels>,
    radius: Pixels,
    image: Arc<RenderImage>,
}

#[derive(Default)]
pub(super) struct TurnFrame {
    complete: Vec<Sheet>,
    drawing: Vec<Sheet>,
    missing: bool,
    pub holding: bool,
    until: Option<Instant>,
    retired: Vec<Arc<RenderImage>>,
}

impl TurnFrame {
    pub fn reset(&mut self) -> Vec<Arc<RenderImage>> {
        std::mem::take(self).retired
    }

    pub fn begin(&mut self, moved: bool, now: Instant, window: &mut Window) -> Option<Duration> {
        self.drawing.clear();
        self.missing = false;
        if moved {
            self.until = Some(now + HOLD);
        }
        self.retired.retain(|image| {
            if self.complete.iter().any(|s| s.image.id == image.id) {
                true
            } else {
                let _ = window.drop_image(image.clone());
                false
            }
        });
        self.until.and_then(|end| end.checked_duration_since(now))
    }

    pub fn retire(&mut self, image: Arc<RenderImage>, window: &mut Window) {
        if self.complete.iter().any(|s| s.image.id == image.id) {
            self.retired.push(image);
        } else {
            let _ = window.drop_image(image);
        }
    }

    pub fn record(
        &mut self,
        bounds: Bounds<Pixels>,
        image: Option<Arc<RenderImage>>,
        radius: Pixels,
    ) {
        if let Some(image) = image {
            self.drawing.push(Sheet {
                bounds,
                image,
                radius,
            });
        } else {
            self.missing = true;
        }
    }

    fn finish(&mut self, now: Instant) {
        if !self.missing && !self.drawing.is_empty() {
            std::mem::swap(&mut self.complete, &mut self.drawing);
        }
        self.drawing.clear();
        self.holding =
            self.missing && !self.complete.is_empty() && self.until.is_some_and(|t| t > now);
    }

    pub fn paint(&mut self, bounds: Bounds<Pixels>, desk: Hsla, window: &mut Window) {
        self.finish(Instant::now());
        if !self.holding {
            return;
        }
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            window.paint_quad(gpui::fill(bounds, desk));
            for sheet in &self.complete {
                let _ = window.kitab_paint_image_native(
                    sheet.bounds,
                    Corners::all(sheet.radius),
                    sheet.image.clone(),
                    0,
                    false,
                );
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::px;

    #[test]
    fn partial_viewport_never_replaces_complete_frame_and_hold_expires() {
        let mut frame = TurnFrame::default();
        let start = Instant::now();
        let image = || {
            Arc::new(RenderImage::new([image::Frame::new(
                image::RgbaImage::new(2, 2),
            )]))
        };
        let first = image();
        frame.record(Bounds::default(), Some(first.clone()), px(0.0));
        frame.finish(start);
        frame.until = Some(start + HOLD);
        frame.record(Bounds::default(), Some(image()), px(0.0));
        frame.record(Bounds::default(), None, px(0.0));
        frame.finish(start);
        assert!(frame.holding);
        assert_eq!(frame.complete[0].image.id, first.id);
        frame.finish(start + HOLD);
        assert!(!frame.holding);
        frame.missing = false;
        frame.record(Bounds::default(), Some(image()), px(0.0));
        frame.finish(start + HOLD);
        assert_ne!(frame.complete[0].image.id, first.id);
        frame.reset();
        assert!(frame.complete.is_empty());
    }
}

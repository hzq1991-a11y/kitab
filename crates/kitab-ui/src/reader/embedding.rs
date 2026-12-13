// SPDX-License-Identifier: AGPL-3.0-or-later

//! Host embedding policy and window-coordinate hit classification.

use super::{Reader, ReaderEvent, Status};
use gpui::{Context, Pixels, Point};

/// A printed-page hit. Controls and links retain priority over source sync.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReaderHit {
    Outside,
    Scrollbar,
    Link,
    Control,
    Page,
}

fn source_click(read_only: bool, hand: bool, control: bool, hit: ReaderHit) -> bool {
    read_only && hit == ReaderHit::Page && (!hand || control)
}

impl Reader {
    /// Restrict this Reader to preview interactions. The policy survives reloads.
    /// Enabling it ends active editing gestures without committing their buffers.
    pub fn set_read_only(&mut self, read_only: bool, cx: &mut Context<Self>) {
        self.read_only = read_only;
        if read_only {
            self.markup.open = false;
            self.markup.tool = None;
            self.markup.drawing = None;
            self.markup.moving = None;
            self.markup.writing = None;
            self.markup.selected = None;
            self.form.typing = None;
            self.form.choosing = None;
            self.placing = false;
            self.pending_recovery = None;
            self.md_coldrag = None;
            self.hand_drag = None;
            // Data files retain their text view; all edit entry points are guarded.
            if let Some(md) = self.md.as_mut() {
                if md.edit.as_ref().is_some_and(|e| e.lang.is_none()) {
                    md.edit = None;
                }
            }
        }
        cx.notify();
    }

    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Classify a window-coordinate point in the printed-page viewport.
    /// Floating UI is dispatched by GPUI before the page's bubbling handler.
    pub fn classify_hit(&self, point: Point<Pixels>) -> ReaderHit {
        if self.status != Status::Open || !self.list.viewport_bounds().contains(&point) {
            return ReaderHit::Outside;
        }
        if self.bar.get().is_some_and(|b| b.contains(&point))
            || self.hbar.get().is_some_and(|b| b.contains(&point))
        {
            return ReaderHit::Scrollbar;
        }
        let Some((page, at)) = self.hit_test_page(point) else {
            return ReaderHit::Outside;
        };
        let contains = |r: kitab_core::RectPt| {
            at.x >= r.x && at.x <= r.x + r.w && at.y >= r.y && at.y <= r.y + r.h
        };
        if self
            .layers
            .links
            .get(&page)
            .is_some_and(|links| links.iter().any(|l| contains(l.rect)))
        {
            return ReaderHit::Link;
        }
        if self
            .form
            .fields
            .get(&page)
            .is_some_and(|fields| fields.iter().any(|f| contains(f.rect)))
            || self.markup.marks.iter().any(|mark| {
                mark.mark.page == page
                    && mark
                        .mark
                        .hits(at, 8.0 / self.px_per_pt(page as usize).max(0.01))
            })
        {
            return ReaderHit::Control;
        }
        ReaderHit::Page
    }

    pub(super) fn hand_off_source_click(
        &self,
        point: Point<Pixels>,
        control: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if source_click(
            self.read_only,
            self.hand_on(),
            control,
            self.classify_hit(point),
        ) {
            cx.emit(ReaderEvent::SourceClick { point });
            cx.stop_propagation();
            true
        } else {
            false
        }
    }

    /// Follow an anchor after a host has installed a Markdown artifact.
    /// This is programmatic navigation and does not cancel host forward sync.
    pub fn navigate_fragment(&mut self, fragment: &str, cx: &mut Context<Self>) -> bool {
        let target = if fragment.starts_with('#') {
            fragment.to_owned()
        } else {
            format!("#{fragment}")
        };
        let Some(at) = self.md.as_ref().and_then(|md| md.doc.anchor(&target)) else {
            return false;
        };
        self.jump(at, cx);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{ReaderHit, source_click};

    #[test]
    fn source_sync_respects_read_only_hand_and_interactive_hits() {
        assert!(source_click(true, false, false, ReaderHit::Page));
        assert!(!source_click(false, false, false, ReaderHit::Page));
        assert!(!source_click(true, true, false, ReaderHit::Page));
        assert!(source_click(true, true, true, ReaderHit::Page));
        for hit in [
            ReaderHit::Outside,
            ReaderHit::Scrollbar,
            ReaderHit::Link,
            ReaderHit::Control,
        ] {
            assert!(!source_click(true, false, true, hit));
            assert!(!source_click(true, true, true, hit));
        }
    }
}

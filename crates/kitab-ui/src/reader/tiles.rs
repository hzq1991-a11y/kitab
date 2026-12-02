// SPDX-License-Identifier: AGPL-3.0-or-later

//! Deep zoom: a page too large to draw whole (maps, scans at 500 % on a
//! high-DPI screen) shows a softer whole-page picture, and on top of it only
//! the parts in view, drawn sharp in tiles. The tiles have their own small
//! cache; the soft picture underneath stays while they arrive, so nothing
//! flickers.

use super::*;
use kitab_core::TilePx;
use std::collections::{HashMap, HashSet, VecDeque};

/// A page larger than this (device pixels) is drawn in tiles.
pub(super) const DEEP_PIXELS: f32 = 8.0e6;
/// Pictures for slow pages stop here, so the stand-in is quick to draw.
const SLOW_PICTURE_PIXELS: f32 = 2.0e6;
/// The whole-page picture under the tiles is at most this large. Pages between
/// this and [`DEEP_PIXELS`] are drawn whole, so A4 at maximum zoom now tiles.
/// Structural choice (M02632): the whole-page picture under the tiles is a
/// *small, fixed* size, not a fraction of the page.
///
/// A deep zoom used to ask for up to 12 Mpix just to have something to stretch
/// until the tiles arrived; every zoom step then rendered a new size, and each
/// new size left another set of vello/wgpu working buffers behind (wgpu's pools
/// and the allocator's heaps only grow). With one small size the buffers are
/// reused and the video-memory curve is flat instead of a staircase.
pub(super) const STAND_IN_PIXELS: f32 = 2.0e6;

/// [`STAND_IN_PIXELS`], overridable with `KITAB_PDF_STAND_IN_MPIX=<n>`: the
/// whole-page picture under the tiles is what makes a deep zoom allocate a big
/// render target, so this is the knob for measuring how much video memory the
/// stand-in costs (M02632).
fn stand_in_pixels() -> f32 {
    static PIXELS: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *PIXELS.get_or_init(|| {
        std::env::var("KITAB_PDF_STAND_IN_MPIX")
            .ok()
            .and_then(|value| value.parse::<f32>().ok())
            .map_or(STAND_IN_PIXELS, |mega| mega * 1.0e6)
    })
}
/// Tile side in device pixels.
const TILE: u32 = 512;
/// Spare sharp tiles kept: 512² RGBA is 1 MiB. The visible working set is
/// pinned separately and may exceed this target on large/high-DPI displays.
const MAX_TILES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TileKey {
    page: u32,
    scale_key: u32,
    rotation: u16,
    generation: u64,
    tx: u32,
    ty: u32,
}

#[derive(Default)]
pub(super) struct Tiles {
    /// Each page's part in view last frame, in its own logical pixels
    /// (x0, y0, x1, y1): worked out before the list draws, which can't be
    /// asked where things are while it draws them.
    pub(super) seen: HashMap<usize, (f32, f32, f32, f32)>,
    map: HashMap<TileKey, Arc<RenderImage>>,
    order: VecDeque<TileKey>,
    pending: HashSet<TileKey>,
    failures: HashMap<TileKey, u8>,
    /// Updated from the sheet's actual paint bounds. These tiles must survive
    /// cache pressure; keeping only an insertion-order FIFO can evict a tile
    /// still on screen when the viewport needs more than 64 of them.
    wanted: HashSet<TileKey>,
    evicted: Vec<Arc<RenderImage>>,
    /// Tiles painted from pixels in memory last frame: on the GPU now, so
    /// the copy in memory can go, as pages do (up to 128 MB at deep zoom).
    painted: std::rc::Rc<std::cell::RefCell<Vec<TileKey>>>,
}

impl Tiles {
    fn insert(&mut self, key: TileKey, image: Arc<RenderImage>) {
        if let Some(old) = self.map.insert(key, image) {
            self.evicted.push(old);
        } else {
            self.order.push_back(key);
        }
        self.trim();
    }

    fn touch(&mut self, key: TileKey) {
        if self.map.contains_key(&key) {
            self.order.retain(|held| *held != key);
            self.order.push_back(key);
        }
    }

    fn trim(&mut self) {
        // Scan once: if every remaining tile is visible, the working set wins.
        let mut left = self.order.len();
        while self.order.len() > MAX_TILES && left > 0 {
            left -= 1;
            let Some(key) = self.order.pop_front() else {
                break;
            };
            if self.wanted.contains(&key) {
                self.order.push_back(key);
            } else if let Some(old) = self.map.remove(&key) {
                self.evicted.push(old);
            }
        }
    }

    /// Let go of every tile (a tab hidden or closed): their GPU textures go
    /// with the next [`Tiles::take_evicted`]. The soft picture under them
    /// stays, and the tiles are drawn again when the page is seen again.
    pub(super) fn clear(&mut self) {
        self.order.clear();
        self.pending.clear();
        self.seen.clear();
        self.painted.borrow_mut().clear();
        self.evicted
            .extend(self.map.drain().map(|(_, image)| image));
    }

    /// Tiles let go of since the last call (their GPU textures can go).
    pub(super) fn take_evicted(&mut self) -> Vec<Arc<RenderImage>> {
        std::mem::take(&mut self.evicted)
    }

    /// Drop the tiles of every layout generation but `generation`.
    ///
    /// A tile holds the page's pixels at one scale and position in that page,
    /// so after a zoom step no tile of the old generation can ever be painted
    /// again. Keeping them until 64 newer ones pushed them out meant a long
    /// Ctrl+wheel run held several screens of dead 1 MB tiles — and their
    /// window textures — for the whole run (M02632 follow-up: mixed zoom and
    /// paging did not give the video memory back).
    pub(super) fn drop_other_generations(&mut self, generation: u64) -> bool {
        let mut gone: Vec<Arc<RenderImage>> = Vec::new();
        self.map.retain(|key, image| {
            if key.generation == generation {
                true
            } else {
                gone.push(image.clone());
                false
            }
        });
        self.order.retain(|key| key.generation == generation);
        self.pending.retain(|key| key.generation == generation);
        self.failures.retain(|key, _| key.generation == generation);
        self.wanted.retain(|key| key.generation == generation);
        let changed = !gone.is_empty();
        self.evicted.extend(gone);
        changed
    }

    /// Tiles painted last frame keep only their GPU copy (a husk).
    pub(super) fn slim_painted(&mut self) {
        let keys: Vec<TileKey> = self.painted.borrow_mut().drain(..).collect();
        for key in keys {
            if let Some(image) = self.map.get_mut(&key)
                && !image.kitab_is_husk()
            {
                *image = Arc::new(RenderImage::kitab_husk(image));
            }
        }
    }

    /// The GPU lost its textures: tiles kept only there are drawn again.
    pub(super) fn drop_husks(&mut self) -> bool {
        let before = self.map.len();
        self.map
            .retain(|_, i| !i.kitab_is_husk() && i.kitab_shared_texture().is_none());
        let map = &self.map;
        self.order.retain(|k| map.contains_key(k));
        before != self.map.len()
    }
}

impl Reader {
    /// Before the list draws: the part of each page in view (for tiles).
    pub(super) fn note_seen_pages(&mut self) {
        self.tiles.seen.clear();
        if self.md.is_some() || self.status != Status::Open {
            return;
        }
        let view = self.list.viewport_bounds();
        let top = self.list.logical_scroll_top().item_ix;
        let last = self.page_count();
        for ix in top..(top + 12).min(last) {
            let Some(sheet) = self.sheet_bounds(ix) else {
                continue;
            };
            if sheet.top() > view.bottom() {
                break;
            }
            self.tiles.seen.insert(
                ix,
                (
                    f32::from(view.left() - sheet.left()).max(0.0),
                    f32::from(view.top() - sheet.top()).max(0.0),
                    f32::from(view.right() - sheet.left()),
                    f32::from(view.bottom() - sheet.top()),
                ),
            );
        }
        let seen = &self.tiles.seen;
        self.tiles
            .wanted
            .retain(|key| seen.contains_key(&(key.page as usize)));
        self.tiles.trim();
    }
}

/// The scale for page pictures: `sharp`, or (a page too large to draw
/// whole) one that keeps the picture to [`STAND_IN_PIXELS`], with whether
/// tiles go on top.
///
/// A `slow` page (its last sharp render took at least `SLOW_PAGE_MS`) keeps its
/// picture to [`SLOW_PICTURE_PIXELS`] instead: a page that takes half a second
/// at fit width takes seconds at 4x, and the reader would sit on a stretched
/// picture all that time. A small picture plus 512-pixel tiles over the part in
/// view is sharp soon after the zoom (M02632).
///
/// The reader itself goes through [`picture_scale_capped`] with the live window
/// budget; this wrapper is the default-budget form the tests pin down.
#[cfg(test)]
pub(super) fn picture_scale(sharp: f32, w: f32, h: f32, sf: f32, slow: bool) -> (f32, bool) {
    picture_scale_capped(sharp, w, h, sf, slow, DEEP_PIXELS)
}

/// How many page pixels the whole-page picture may take at this window size.
///
/// A page at fit width is about 2.4 window-heights' worth of pixels, so a window
/// whose fit-width page is a bit over [`DEEP_PIXELS`] used to fall back to the
/// 2-Mpix stand-in: in a maximised window that is a 4-5x upscale, and if the
/// tiles do not arrive the page stays blurry (M04023, maximised text looked
/// softer than windowed). Allow the picture the viewport needs, up to a hard
/// 24 Mpix (96 MB) so a huge poster still goes the tile way.
pub(super) fn viewport_cap_pixels(vw: f32, vh: f32, sf: f32) -> f32 {
    ((vw * sf) * (vh * sf) * 2.6).clamp(DEEP_PIXELS, MAX_WHOLE_PIXELS)
}

/// The whole-page picture may not exceed this, whatever the window (D31 follow-up).
const MAX_WHOLE_PIXELS: f32 = 24.0e6;

/// [`picture_scale`] with an explicit budget for the whole-page picture.
pub(super) fn picture_scale_capped(
    sharp: f32,
    w: f32,
    h: f32,
    sf: f32,
    slow: bool,
    cap: f32,
) -> (f32, bool) {
    let pixels = (w * sf) * (h * sf);
    // A slow page keeps a small picture even when it would fit whole: the
    // whole page is exactly what takes seconds to draw.
    if slow && pixels > SLOW_PICTURE_PIXELS {
        return (sharp * (SLOW_PICTURE_PIXELS / pixels).sqrt(), true);
    }
    if pixels > cap {
        (sharp * (stand_in_pixels() / pixels).sqrt(), true)
    } else {
        (sharp, false)
    }
}

impl Reader {
    /// The sharp tiles over the part of page `ix` in view (`w` × `h` logical
    /// pixels at device `scale`); those not drawn yet are asked for.
    pub(super) fn tile_layer(
        &mut self,
        ix: usize,
        (w, h): (f32, f32),
        scale: f32,
        sf: f32,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        // What we hold for this page at this scale: drawn wherever it is, and
        // clipped by the list. Which tiles are *wanted* is decided at paint
        // time, from where the sheet actually is (see below).
        let (dw, dh) = ((w * sf).ceil() as u32, (h * sf).ceil() as u32);
        let mut out = Vec::new();
        // Tiles shown from pixels in memory this frame (slimmed after it).
        let mut fresh = Vec::new();
        let page = ix as u32;
        let scale_key = scale_key(scale);
        let generation = self.generation;
        let held: Vec<(TileKey, Arc<RenderImage>)> = self
            .tiles
            .map
            .iter()
            .filter(|(key, _)| {
                key.page == page
                    && key.scale_key == scale_key
                    && key.rotation == self.rotation
                    && key.generation == generation
            })
            .map(|(key, image)| (*key, image.clone()))
            .collect();
        for (key, image) in held {
            let rect = TilePx {
                x: key.tx * TILE,
                y: key.ty * TILE,
                w: TILE.min(dw.saturating_sub(key.tx * TILE)),
                h: TILE.min(dh.saturating_sub(key.ty * TILE)),
            };
            if rect.w == 0 || rect.h == 0 {
                continue;
            }
            if !image.kitab_is_husk() {
                fresh.push(key);
            }
            out.push(
                super::raster::page_image(image, rect.w as f32 / sf, rect.h as f32 / sf, px(0.0))
                    .absolute()
                    .left(px(rect.x as f32 / sf))
                    .top(px(rect.y as f32 / sf))
                    .into_any_element(),
            );
        }

        // Ask for the tiles that are missing *where the sheet is now*.
        //
        // This has to happen in the paint phase: right after a zoom the list has
        // not laid the pages out at their new places yet, so the rect cached
        // before drawing (`tiles.seen`) still describes the previous layout. The
        // requests then went to the old area, and with no further input no frame
        // followed to correct them — the page sat on its soft stand-in until
        // something (a wheel notch, a pointer move) caused another paint
        // (M02632).
        {
            let this = cx.weak_entity();
            let scale_for_request = scale;
            out.push(
                gpui::canvas(
                    |_, _, _| (),
                    move |bounds: Bounds<Pixels>, _, window: &mut Window, cx: &mut App| {
                        let area = Bounds {
                            origin: gpui::Point {
                                x: px(0.0),
                                y: px(0.0),
                            },
                            size: window.viewport_size(),
                        };
                        let visible = bounds.intersect(&area);
                        let x0 = (visible.left() - bounds.left()).max(px(0.0));
                        let y0 = (visible.top() - bounds.top()).max(px(0.0));
                        let x1 = (visible.right() - bounds.left()).min(bounds.size.width);
                        let y1 = (visible.bottom() - bounds.top()).min(bounds.size.height);
                        if x1 <= x0 || y1 <= y0 {
                            return;
                        }
                        let rect = TilePx {
                            x: (f32::from(x0) * sf) as u32,
                            y: (f32::from(y0) * sf) as u32,
                            w: ((f32::from(x1) - f32::from(x0)) * sf).ceil() as u32,
                            h: ((f32::from(y1) - f32::from(y0)) * sf).ceil() as u32,
                        };
                        cx.defer(move |cx| {
                            let _ = this.update(cx, |reader, cx| {
                                reader.request_tiles_in(
                                    page,
                                    scale_for_request,
                                    generation,
                                    rect,
                                    (dw, dh),
                                    cx,
                                );
                            });
                        });
                    },
                )
                .absolute()
                .top_0()
                .left_0()
                // The page's own size on purpose: a zero-area canvas is never
                // painted, and the paint phase is where the sheet's real bounds
                // are known (that is the whole point of asking there).
                .w(px(w))
                .h(px(h))
                .into_any_element(),
            );
        }
        // Run after every tile, even when no new pixels arrived. A shared
        // handle can expire before its first paint; the miss must wake another
        // frame so render_frame drops the stale entry and requests it again.
        let painted = self.tiles.painted.clone();
        let this = cx.weak_entity();
        let seen_misses = self.seen_misses;
        out.push(
            gpui::canvas(
                |_, _, _| (),
                move |_, _, window, cx| {
                    if gpui::kitab_image_misses() != seen_misses {
                        window.defer(cx, |window, _| window.refresh());
                    }
                    if !fresh.is_empty() {
                        let first = painted.borrow().is_empty();
                        painted.borrow_mut().extend(fresh.iter().copied());
                        if first {
                            window.defer(cx, move |_, cx| {
                                let _ = this.update(cx, |r, _| r.tiles.slim_painted());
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
            .into_any_element(),
        );
        out
    }

    /// Ask for the tiles covering `rect` (device pixels of the page), given the
    /// page's device size; those already held are left alone.
    fn request_tiles_in(
        &mut self,
        page: u32,
        scale: f32,
        generation: u64,
        rect: TilePx,
        (dw, dh): (u32, u32),
        cx: &mut Context<Self>,
    ) {
        if generation != self.generation {
            return;
        }
        let base = TileKey {
            page,
            scale_key: scale_key(scale),
            rotation: self.rotation,
            generation,
            tx: 0,
            ty: 0,
        };
        let first_x = rect.x / TILE;
        let last_x = (rect.x + rect.w.max(1) - 1) / TILE;
        let first_y = rect.y / TILE;
        let last_y = (rect.y + rect.h.max(1) - 1) / TILE;
        self.tiles.wanted.retain(|key| key.page != page);
        let mut requested = Vec::new();
        for ty in first_y..=last_y {
            for tx in first_x..=last_x {
                if tx * TILE >= dw || ty * TILE >= dh {
                    continue;
                }
                let key = TileKey { tx, ty, ..base };
                self.tiles.wanted.insert(key);
                if self.tiles.map.contains_key(&key) {
                    self.tiles.touch(key);
                    continue;
                }
                let tile = TilePx {
                    x: tx * TILE,
                    y: ty * TILE,
                    w: TILE.min(dw.saturating_sub(tx * TILE)),
                    h: TILE.min(dh.saturating_sub(ty * TILE)),
                };
                if tile.w == 0 || tile.h == 0 {
                    continue;
                }
                requested.push((key, tile));
            }
        }
        self.tiles.trim();
        for (key, tile) in requested {
            self.request_tile(key, tile, scale, cx);
        }
    }

    fn request_tile(&mut self, key: TileKey, rect: TilePx, scale: f32, cx: &mut Context<Self>) {
        let Some(doc) = self.doc else { return };
        if self.tiles.failures.get(&key).copied().unwrap_or(0) >= 3
            || !self.tiles.pending.insert(key)
        {
            return;
        }
        let engine = self.engine.clone();
        let tint = self.page_tint(cx);
        let req = RenderRequest {
            page: key.page,
            scale,
            rotation: key.rotation,
            tile: Some(rect),
            generation: key.generation,
        };
        cx.spawn(async move |this, cx| {
            let rendered = cx
                .background_spawn(async move {
                    // Tinted tiles are recoloured on the CPU; untinted ones can
                    // arrive as the GPU texture (decisions D20).
                    match tint {
                        Some(t) => engine.render(doc, req).ok().flatten().map(|mut bitmap| {
                            t.apply(&mut bitmap.bgra);
                            kitab_core::Rendered::Bytes(bitmap)
                        }),
                        None => engine.render_shared(doc, req).ok().flatten(),
                    }
                })
                .await;
            let _ = this.update(cx, |r, cx| {
                r.tiles.pending.remove(&key);
                // Zoomed or turned meanwhile: not wanted any more.
                if key.generation != r.generation {
                    return;
                }
                let Some(rendered) = rendered else {
                    if r.tiles.wanted.contains(&key) {
                        let failed = r.tiles.failures.entry(key).or_default();
                        *failed = failed.saturating_add(1);
                        let attempts = *failed;
                        kitab_os::trace::mark(&format!(
                            "tile {} {},{} attempt {attempts} failed",
                            key.page, key.tx, key.ty
                        ));
                        if attempts < 3 {
                            r.wake_after(Duration::from_millis(150 * u64::from(attempts)), cx);
                        }
                    }
                    return;
                };
                r.tiles.failures.remove(&key);
                let image = match rendered {
                    kitab_core::Rendered::Bytes(bitmap) => {
                        RgbaImage::from_raw(bitmap.width, bitmap.height, bitmap.bgra)
                            .map(|buffer| Arc::new(RenderImage::new([Frame::new(buffer)])))
                    }
                    kitab_core::Rendered::Shared(page) => {
                        // Tiles come back in colour for now, but the engine may
                        // hand out a coverage page here too (D23).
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
                            None => RenderImage::kitab_from_shared_texture(page.handle, size),
                        }))
                    }
                };
                if let Some(image) = image {
                    r.tiles.insert(key, image);
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_TILES, TileKey, Tiles, picture_scale};
    use gpui::RenderImage;
    use image::{Frame, RgbaImage};
    use std::sync::Arc;

    fn key(tx: u32) -> TileKey {
        TileKey {
            page: 0,
            scale_key: 100,
            rotation: 0,
            generation: 1,
            tx,
            ty: 0,
        }
    }

    fn image() -> Arc<RenderImage> {
        Arc::new(RenderImage::new([Frame::new(RgbaImage::new(1, 1))]))
    }

    #[test]
    fn visible_tiles_survive_pressure_then_offscreen_tiles_are_reclaimed() {
        let mut tiles = Tiles::default();
        let count = MAX_TILES as u32 + 6;
        tiles.wanted.extend((0..count).map(key));
        for tx in 0..count {
            tiles.insert(key(tx), image());
        }
        assert_eq!(
            tiles.map.len(),
            count as usize,
            "the viewport exceeds the cache target"
        );
        assert!((0..count).all(|tx| tiles.map.contains_key(&key(tx))));
        assert!(tiles.take_evicted().is_empty());

        tiles.wanted.retain(|held| held.tx == count - 1);
        tiles.trim();
        assert_eq!(tiles.map.len(), MAX_TILES);
        assert!(tiles.map.contains_key(&key(count - 1)));
        assert_eq!(tiles.take_evicted().len(), 6);
    }

    #[test]
    fn recently_used_spare_tile_survives_the_next_insert() {
        let mut tiles = Tiles::default();
        for tx in 0..MAX_TILES as u32 {
            tiles.insert(key(tx), image());
        }
        tiles.touch(key(0));
        tiles.insert(key(MAX_TILES as u32), image());
        assert!(tiles.map.contains_key(&key(0)));
        assert!(!tiles.map.contains_key(&key(1)));
        assert_eq!(tiles.map.len(), MAX_TILES);
    }

    #[test]
    fn generation_change_clears_pending_and_visible_keys_without_images() {
        let mut tiles = Tiles::default();
        tiles.pending.insert(key(0));
        tiles.wanted.insert(key(0));
        assert!(!tiles.drop_other_generations(2));
        assert!(tiles.pending.is_empty());
        assert!(tiles.wanted.is_empty());
    }

    #[test]
    fn large_pages_get_a_smaller_picture_and_tiles() {
        assert_eq!(picture_scale(2.0, 600.0, 800.0, 1.0, false), (2.0, false));
        let (s, deep) = picture_scale(10.0, 8000.0, 8000.0, 1.0, false);
        assert!(deep);
        let pixels = (8000.0 * s / 10.0) * (8000.0 * s / 10.0);
        assert!((pixels - super::STAND_IN_PIXELS).abs() / super::STAND_IN_PIXELS < 0.01);
    }

    /// A page that takes half a second at fit width would take seconds at 4x:
    /// its picture stops at `SLOW_PICTURE_PIXELS` and the tiles do the rest.
    #[test]
    fn slow_pages_keep_a_small_picture() {
        // 612x792 pt at 4x on a 1.5 scale factor: 7.8 megapixels.
        let (s, deep) = picture_scale(6.0, 2448.0, 3168.0, 1.5, true);
        assert!(deep);
        let pixels = (2448.0 * 1.5 * s / 6.0) * (3168.0 * 1.5 * s / 6.0);
        assert!((pixels - super::SLOW_PICTURE_PIXELS).abs() / super::SLOW_PICTURE_PIXELS < 0.01);
        // At fit width it is left alone.
        assert_eq!(picture_scale(1.8, 612.0, 792.0, 1.5, true), (1.8, false));
    }

    #[test]
    fn clearing_lets_every_tile_go_to_the_gpu_release_list() {
        let mut tiles = Tiles::default();
        for i in 0..3 {
            let buffer = image::RgbaImage::new(1, 1);
            let key = TileKey {
                page: 0,
                scale_key: 1,
                rotation: 0,
                generation: 0,
                tx: i,
                ty: 0,
            };
            tiles.insert(key, Arc::new(RenderImage::new([image::Frame::new(buffer)])));
        }
        tiles.clear();
        assert!(tiles.map.is_empty() && tiles.order.is_empty());
        assert_eq!(tiles.take_evicted().len(), 3);
        assert!(tiles.take_evicted().is_empty());
    }
}

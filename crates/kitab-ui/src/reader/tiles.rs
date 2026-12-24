// SPDX-License-Identifier: AGPL-3.0-or-later

//! Deep zoom: a page too large to draw whole (maps, scans at 500 % on a
//! high-DPI screen) shows a softer whole-page picture, and on top of it only
//! the parts in view, drawn sharp in tiles. The tiles have their own small
//! cache; the soft picture underneath stays while they arrive, so nothing
//! flickers.

use super::*;
use crate::cache::scale_from_key;
use kitab_core::TilePx;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::Instant;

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
/// Retries wait for a deadline even if another frame arrives in the meantime.
/// The delay is capped, so a stationary viewport can recover after a transient error.
const TILE_RETRY_INITIAL_DELAY: Duration = Duration::from_millis(150);
const TILE_RETRY_MAX_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy)]
struct TileRetry {
    attempts: u8,
    backoff_step: u8,
    retry_at: Instant,
}

impl TileRetry {
    fn failed(previous: Option<Self>, now: Instant) -> Self {
        let attempts = previous.map_or(1, |retry| retry.attempts.saturating_add(1));
        let backoff_step = previous
            .map_or(0, |retry| retry.backoff_step.saturating_add(1))
            .min(6);
        let multiplier = 1_u32 << u32::from(backoff_step);
        let delay = (TILE_RETRY_INITIAL_DELAY * multiplier).min(TILE_RETRY_MAX_DELAY);
        Self {
            attempts,
            backoff_step,
            retry_at: now + delay,
        }
    }

    fn cancelled(previous: Option<Self>, now: Instant) -> Self {
        // Repeated cancellations share the timed backoff, without counting as errors.
        let mut retry = Self::failed(previous, now);
        retry.attempts = previous.map_or(0, |retry| retry.attempts);
        retry
    }

    fn remaining(self, now: Instant) -> Duration {
        self.retry_at.saturating_duration_since(now)
    }
}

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
    pending: crate::render_schedule::Pending<TileKey>,
    /// Retry deadlines and counts; cancellations wait too but do not count as errors.
    failures: HashMap<TileKey, TileRetry>,
    /// Updated from the sheet's actual paint bounds. These tiles must survive
    /// cache pressure; keeping only an insertion-order FIFO can evict a tile
    /// still on screen when the viewport needs more than 64 of them.
    wanted: HashSet<TileKey>,
    /// Per-request atomics let worker checks stay lock-free while GPU state is held.
    live_wanted: HashMap<TileKey, std::sync::Weak<std::sync::atomic::AtomicBool>>,
    evicted: Vec<Arc<RenderImage>>,
    /// Tiles painted from pixels in memory last frame: on the GPU now, so
    /// the copy in memory can go, as pages do (up to 128 MB at deep zoom).
    painted: std::rc::Rc<std::cell::RefCell<Vec<TileKey>>>,
}

impl Drop for Tiles {
    fn drop(&mut self) {
        for weak in self.live_wanted.values() {
            if let Some(flag) = weak.upgrade() {
                flag.store(false, std::sync::atomic::Ordering::Release);
            }
        }
    }
}

impl Tiles {
    /// Counts for the opt-in frame trace. Kept behind the trace call at the
    /// call site so normal frames do not walk the cache.
    pub(super) fn trace_counts(&self, generation: u64) -> (usize, usize, usize) {
        let ready = self
            .map
            .keys()
            .filter(|key| key.generation == generation)
            .count();
        (self.pending.len(), ready, self.wanted.len())
    }
    fn publish_wanted(&mut self) {
        self.pending.retain(|key| self.wanted.contains(key));
        self.live_wanted.retain(|key, weak| {
            let Some(flag) = weak.upgrade() else {
                return false;
            };
            if !self.wanted.contains(key) {
                flag.store(false, std::sync::atomic::Ordering::Release);
            }
            true
        });
    }

    fn wanted_for(&mut self, key: TileKey) -> crate::engine::Wanted {
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(
            self.wanted.contains(&key),
        ));
        self.live_wanted.insert(key, Arc::downgrade(&flag));
        Arc::new(move || flag.load(std::sync::atomic::Ordering::Acquire))
    }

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
        self.failures.clear();
        self.wanted.clear();
        self.publish_wanted();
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
        self.publish_wanted();
        let changed = !gone.is_empty();
        self.evicted.extend(gone);
        changed
    }

    /// Older sharp tiles of `page`, oldest first, for the experimental
    /// seamless zoom preview. Newer generations are drawn over older ones;
    /// all of them are resampled to the live sheet scale by `tile_layer`.
    /// Keeping them bounded by the normal tile target avoids letting a long
    /// zoom run accumulate an unbounded history of allocations.
    fn fallback_layers(
        &self,
        page: u32,
        rotation: u16,
        generation: u64,
    ) -> Vec<(TileKey, Arc<RenderImage>)> {
        let mut held: Vec<_> = self
            .map
            .iter()
            .filter(|(key, _)| {
                key.page == page && key.rotation == rotation && key.generation != generation
            })
            .map(|(key, image)| (*key, image.clone()))
            .collect();
        held.sort_by_key(|(key, _)| (key.generation, key.ty, key.tx));
        held
    }

    /// Whether every tile wanted for `page` at this generation is available.
    /// Until then an older generation may fill the gaps under the sharp tiles.
    fn page_tiles_ready(&self, page: u32, generation: u64) -> bool {
        let mut any = false;
        for key in &self.wanted {
            if key.page == page && key.generation == generation {
                any = true;
                if !self.map.contains_key(key) {
                    return false;
                }
            }
        }
        any
    }

    /// Release only the superseded tiles of a page whose new set is complete.
    /// Other visible pages may still be waiting for their target tiles.
    pub(super) fn drop_older_generations_for_page(&mut self, page: u32, generation: u64) -> bool {
        let mut gone: Vec<Arc<RenderImage>> = Vec::new();
        self.map.retain(|key, image| {
            if key.page != page || key.generation == generation {
                true
            } else {
                gone.push(image.clone());
                false
            }
        });
        self.order
            .retain(|key| key.page != page || key.generation == generation);
        self.pending
            .retain(|key| key.page != page || key.generation == generation);
        self.failures
            .retain(|key, _| key.page != page || key.generation == generation);
        self.wanted
            .retain(|key| key.page != page || key.generation == generation);
        self.publish_wanted();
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
            if sheet.bottom() <= view.top()
                || sheet.right() <= view.left()
                || sheet.left() >= view.right()
            {
                continue;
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
        self.pending.generation(self.generation);
        self.pending.priorities(|key| {
            if seen.contains_key(&(key.page as usize)) {
                0
            } else {
                2
            }
        });
        if !crate::render_schedule::legacy() && !seen.is_empty() {
            let lo = *seen.keys().min().unwrap() as u32;
            let hi = *seen.keys().max().unwrap() as u32;
            self.pending.retain_viewport(|key| {
                key.page.saturating_add(1) >= lo && key.page <= hi.saturating_add(1)
            });
        }
        self.tiles
            .wanted
            .retain(|key| seen.contains_key(&(key.page as usize)));
        self.tiles.publish_wanted();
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
/// Stay below GPUI's 16384-pixel atlas edge, including on the CPU fallback.
/// Area alone does not bound the texture size of a narrow receipt or a long map.
const MAX_PICTURE_SIDE: f32 = 8192.0;

/// [`picture_scale`] with an explicit budget for the whole-page picture.
pub(super) fn picture_scale_capped(
    sharp: f32,
    w: f32,
    h: f32,
    sf: f32,
    slow: bool,
    cap: f32,
) -> (f32, bool) {
    let (dw, dh) = (w * sf, h * sf);
    let pixels = dw * dh;
    let longest_side = dw.max(dh);
    // A slow page keeps a small picture even when it would fit whole: the
    // whole page is exactly what takes seconds to draw.
    let slow = slow && pixels > SLOW_PICTURE_PIXELS;
    if !slow && pixels <= cap && longest_side <= MAX_PICTURE_SIDE {
        return (sharp, false);
    }
    let budget = if slow {
        SLOW_PICTURE_PIXELS
    } else {
        stand_in_pixels()
    };
    let fraction = (budget / pixels)
        .sqrt()
        .min(MAX_PICTURE_SIDE / longest_side)
        .min(1.0);
    (sharp * fraction, true)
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
        allow_requests: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        // What we hold for this page at this scale: drawn wherever it is, and
        // clipped by the list. Which tiles are *wanted* is decided at paint
        // time, from where the sheet actually is (see below).
        // R1's upward-rounded geometric keys were rejected in real-window A/B:
        // they added boundary tiles and made the dense page regress. Keep the
        // requested scale/generation semantics; the optional seamless mode
        // below only overlays older generations while its gesture is live.
        let (render_scale, cache_generation, ratio) = (scale, self.generation, 1.0_f32);
        let (dw, dh) = (
            (w * render_scale).ceil() as u32,
            (h * render_scale).ceil() as u32,
        );
        let mut out = Vec::new();
        // Tiles shown from pixels in memory this frame (slimmed after it).
        let mut fresh = Vec::new();
        let page = ix as u32;
        let scale_key = scale_key(render_scale);
        let generation = cache_generation;
        // Settings › Reading › Infinite zoom (experimental): keep the old
        // sharp tiles as a lower layer while the new generation is missing.
        // They represent the same page coordinates, so scaling each tile's
        // fixed raster rectangle by live/old device scale is enough to keep
        // text and scans anchored while the page stretches under the pointer.
        if self.infinite_zoom {
            for (key, image) in self.tiles.fallback_layers(page, self.rotation, generation) {
                let old_scale = scale_from_key(key.scale_key);
                let ratio = scale / old_scale;
                let size = image.size(0);
                let (tw, th) = (size.width.0 as f32, size.height.0 as f32);
                if !ratio.is_finite()
                    || ratio <= 0.0
                    || tw <= 0.0
                    || th <= 0.0
                    || !old_scale.is_finite()
                    || old_scale <= 0.0
                {
                    continue;
                }
                if !image.kitab_is_husk() {
                    fresh.push(key);
                }
                out.push(
                    super::raster::page_image(image, tw * ratio / sf, th * ratio / sf, px(0.0))
                        .absolute()
                        .left(px(key.tx as f32 * TILE as f32 * ratio / sf))
                        .top(px(key.ty as f32 * TILE as f32 * ratio / sf))
                        .into_any_element(),
                );
            }
        }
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
                super::raster::page_image(
                    image,
                    rect.w as f32 / sf / ratio,
                    rect.h as f32 / sf / ratio,
                    px(0.0),
                )
                .absolute()
                .left(px(rect.x as f32 / sf / ratio))
                .top(px(rect.y as f32 / sf / ratio))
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
            let scale_for_request = render_scale;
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
                        // The canvas measures the live sheet in window pixels.
                        // Convert to the level's render pixels before indexing
                        // its tile grid (ratio is 1 for the default path).
                        let rect = TilePx {
                            x: (f32::from(x0) * sf * ratio) as u32,
                            y: (f32::from(y0) * sf * ratio) as u32,
                            w: ((f32::from(x1) - f32::from(x0)) * sf * ratio).ceil() as u32,
                            h: ((f32::from(y1) - f32::from(y0)) * sf * ratio).ceil() as u32,
                        };
                        if allow_requests {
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
                        }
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
        if self.parked || generation != self.generation {
            return;
        }
        let trace_tile_lookup = crate::render_trace::frame_enabled();
        let mut lookup_hits = 0_usize;
        let mut lookup_misses = 0_usize;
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
                    if trace_tile_lookup {
                        lookup_hits += 1;
                    }
                    self.tiles.touch(key);
                    continue;
                }
                if trace_tile_lookup {
                    lookup_misses += 1;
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
        if trace_tile_lookup && lookup_hits + lookup_misses > 0 {
            crate::render_trace::tile_lookup(
                page,
                base.scale_key,
                generation,
                lookup_hits,
                lookup_misses,
            );
        }
        // Publish only the complete new set: clearing a page and then adding its
        // still-visible tiles must not create a transient cancellation window.
        self.tiles.publish_wanted();
        self.tiles.trim();
        for (key, tile) in requested {
            self.request_tile(key, tile, scale, cx);
        }
    }

    fn retry_tile(&mut self, key: TileKey, error: Option<&str>, cx: &mut Context<Self>) {
        if self.parked || !self.tiles.wanted.contains(&key) {
            return;
        }
        let now = Instant::now();
        let previous = self.tiles.failures.get(&key).copied();
        let retry = match error {
            Some(error) => {
                let retry = TileRetry::failed(previous, now);
                kitab_os::trace::mark(&format!(
                    "tile {} {},{} attempt {} failed: {error}",
                    key.page, key.tx, key.ty, retry.attempts
                ));
                retry
            }
            None => TileRetry::cancelled(previous, now),
        };
        self.tiles.failures.insert(key, retry);
        self.wake_after(retry.remaining(now), cx);
    }

    fn request_tile(&mut self, key: TileKey, rect: TilePx, scale: f32, cx: &mut Context<Self>) {
        let Some(doc) = self.doc else { return };
        if self.parked || self.tiles.pending.contains(&key) {
            return;
        }
        if let Some(retry) = self.tiles.failures.get(&key) {
            let remaining = retry.remaining(Instant::now());
            if !remaining.is_zero() {
                self.wake_after(remaining, cx);
                return;
            }
        }
        let Some(ticket) = self.tiles.pending.insert(key, 1) else {
            return;
        };
        let wanted = self.tiles.wanted_for(key);
        let engine = self.engine.clone();
        let tint = self.page_tint(cx);
        let req = RenderRequest {
            page: key.page,
            scale,
            rotation: key.rotation,
            tile: Some(rect),
            generation: self.generation,
        };
        let mut timing = RenderTrace::enqueue(doc, req, "tile_demand");
        let live_ticket = ticket.clone();
        let wanted: crate::engine::Wanted = Arc::new(move || live_ticket.live() && wanted());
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
                let _ = this.update(cx, |r, cx| {
                    if r.tiles.pending.remove(&key, &ticket) {
                        cx.notify();
                    }
                });
                return;
            }
            let (rendered, timing) = cx
                .background_spawn(async move {
                    let _permit = permit;
                    // Tinted tiles are recoloured on the CPU; untinted ones can
                    // arrive as the GPU texture (decisions D20).
                    let rendered = timing.run(|| match tint {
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
                    (rendered, timing)
                })
                .await;
            if let Some(line) = timing.received(&rendered) {
                crate::render_trace::write_line(line);
            }
            let _ = this.update(cx, |r, cx| {
                if !r.tiles.pending.remove(&key, &ticket) {
                    return;
                }
                // A hidden tab has cleared its working set, so late results must not refill it.
                if r.parked || !r.tiles.wanted.contains(&key) || key.generation != r.generation {
                    return;
                }
                let rendered = match rendered {
                    Ok(Some(rendered)) => rendered,
                    Ok(None) => {
                        r.retry_tile(key, None, cx);
                        return;
                    }
                    Err(error) => {
                        r.retry_tile(key, Some(&error), cx);
                        return;
                    }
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
                    if r.tiles.page_tiles_ready(key.page, key.generation) {
                        r.tiles
                            .drop_older_generations_for_page(key.page, key.generation);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_PICTURE_SIDE, MAX_TILES, TILE_RETRY_INITIAL_DELAY, TILE_RETRY_MAX_DELAY, TileKey,
        TileRetry, Tiles, picture_scale, picture_scale_capped,
    };
    use gpui::RenderImage;
    use image::{Frame, RgbaImage};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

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
    fn older_tile_generations_remain_available_until_the_new_page_set_is_ready() {
        let mut tiles = Tiles::default();
        let old = TileKey {
            generation: 3,
            ..key(0)
        };
        let latest_old = TileKey {
            generation: 4,
            tx: 1,
            ..key(0)
        };
        let current = TileKey {
            generation: 5,
            ..key(0)
        };
        tiles.insert(old, image());
        tiles.insert(latest_old, image());
        tiles.wanted.insert(current);
        assert!(!tiles.page_tiles_ready(0, 5));
        let fallback = tiles.fallback_layers(0, 0, 5);
        assert_eq!(
            fallback
                .iter()
                .map(|(k, _)| k.generation)
                .collect::<Vec<_>>(),
            vec![3, 4],
            "older layers are drawn in order, with the nearest generation on top"
        );
        tiles.insert(current, image());
        assert!(tiles.page_tiles_ready(0, 5));
        assert!(tiles.drop_older_generations_for_page(0, 5));
        assert!(tiles.map.keys().all(|k| k.generation == 5));
        assert!(tiles.fallback_layers(0, 0, 5).is_empty());
        assert_eq!(tiles.take_evicted().len(), 2);
    }

    #[test]
    fn worker_wanted_tracks_visibility_without_cancelling_retained_keys() {
        let mut tiles = Tiles::default();
        tiles.wanted.extend([key(0), key(1)]);
        let first = tiles.wanted_for(key(0));
        let second = tiles.wanted_for(key(1));
        assert!(first() && second());
        tiles.wanted.retain(|held| *held == key(1));
        tiles.publish_wanted();
        assert!(!first());
        assert!(second());
        // Publishing a complete viewport does not briefly clear retained work.
        tiles.wanted.insert(key(2));
        tiles.publish_wanted();
        assert!(second());
        tiles.clear();
        assert!(!second());
    }

    #[test]
    fn generation_change_and_reader_drop_cancel_worker_requests() {
        let mut tiles = Tiles::default();
        tiles.wanted.insert(key(0));
        let old = tiles.wanted_for(key(0));
        tiles.drop_other_generations(2);
        assert!(!old());
        let next = TileKey {
            generation: 2,
            ..key(0)
        };
        tiles.wanted.insert(next);
        let current = tiles.wanted_for(next);
        assert!(current());
        drop(tiles);
        assert!(!current());
    }

    #[test]
    fn returning_to_same_tile_never_revives_cancelled_work() {
        let mut tiles = Tiles::default();
        tiles.wanted.insert(key(0));
        let old_ticket = tiles.pending.insert(key(0), 1).unwrap();
        let old_wanted = tiles.wanted_for(key(0));
        tiles.clear();
        tiles.wanted.insert(key(0));
        let replacement = tiles.pending.insert(key(0), 1).unwrap();
        let replacement_wanted = tiles.wanted_for(key(0));
        tiles.publish_wanted();
        assert!(!old_ticket.live() && !old_wanted());
        assert!(replacement.live() && replacement_wanted());
        assert!(!tiles.pending.remove(&key(0), &old_ticket));
        assert!(tiles.pending.contains(&key(0)));
    }

    #[test]
    fn finished_worker_flags_are_pruned_from_ui_state() {
        let mut tiles = Tiles::default();
        tiles.wanted.insert(key(0));
        let wanted = tiles.wanted_for(key(0));
        assert_eq!(tiles.live_wanted.len(), 1);
        drop(wanted);
        tiles.publish_wanted();
        assert!(tiles.live_wanted.is_empty());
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
        tiles.pending.insert(key(0), 1);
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
    fn retry_deadlines_keep_working_after_three_failures_and_cap_the_delay() {
        let mut now = Instant::now();
        let mut retry = None;
        for attempt in 1..=260 {
            let next = TileRetry::failed(retry, now);
            let delay = next.remaining(now);
            assert!(delay >= TILE_RETRY_INITIAL_DELAY && delay <= TILE_RETRY_MAX_DELAY);
            if attempt == 3 {
                assert_eq!(delay, Duration::from_millis(600));
                assert_eq!(
                    next.remaining(now + delay - Duration::from_millis(1)),
                    Duration::from_millis(1)
                );
            }
            if attempt >= 7 {
                assert_eq!(delay, TILE_RETRY_MAX_DELAY);
            }
            now += delay;
            assert!(
                next.remaining(now).is_zero(),
                "the tile may be requested again"
            );
            retry = Some(next);
        }
    }

    #[test]
    fn cancellations_back_off_without_counting_as_render_errors() {
        let now = Instant::now();
        let first = TileRetry::cancelled(None, now);
        assert_eq!(first.attempts, 0);
        assert_eq!(first.remaining(now), TILE_RETRY_INITIAL_DELAY);
        let now = first.retry_at;
        let second = TileRetry::cancelled(Some(first), now);
        assert_eq!(second.attempts, 0);
        assert!(second.remaining(now) > TILE_RETRY_INITIAL_DELAY);
        let failed = TileRetry::failed(Some(second), second.retry_at);
        assert_eq!(failed.attempts, 1);
        let cancelled = TileRetry::cancelled(Some(failed), failed.retry_at);
        assert_eq!(cancelled.attempts, 1);
        assert!(!cancelled.remaining(failed.retry_at).is_zero());
    }

    #[test]
    fn long_pages_tile_even_below_the_area_budget_and_keep_a_safe_picture() {
        for (w, h, sf) in [
            (400.0, 19000.0, 1.0),
            (19000.0, 400.0, 1.0),
            (200.0, 9500.0, 2.0),
        ] {
            for slow in [false, true] {
                let sharp = sf;
                let (scale, deep) = picture_scale_capped(sharp, w, h, sf, slow, 24.0e6);
                assert!(deep, "{w}x{h} at {sf}x needs tiles despite its small area");
                assert!(scale > 0.0 && scale < sharp);
                let fraction = scale / sharp;
                assert!((w * sf * fraction).ceil() <= MAX_PICTURE_SIDE);
                assert!((h * sf * fraction).ceil() <= MAX_PICTURE_SIDE);
            }
        }
        assert_eq!(
            picture_scale(1.0, MAX_PICTURE_SIDE, 8.0, 1.0, false),
            (1.0, false)
        );
        let (scale, deep) = picture_scale(1.0, MAX_PICTURE_SIDE + 1.0, 8.0, 1.0, false);
        assert!(
            deep && scale < 1.0,
            "an edge-only limit must never upscale the stand-in"
        );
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
        tiles.pending.insert(key(0), 1);
        tiles.wanted.insert(key(0));
        tiles
            .failures
            .insert(key(0), TileRetry::failed(None, Instant::now()));
        tiles.clear();
        assert!(tiles.map.is_empty() && tiles.order.is_empty());
        assert!(tiles.pending.is_empty() && tiles.wanted.is_empty() && tiles.failures.is_empty());
        assert_eq!(tiles.take_evicted().len(), 3);
        assert!(tiles.take_evicted().is_empty());
    }
}

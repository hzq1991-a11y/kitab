// SPDX-License-Identifier: AGPL-3.0-or-later

//! Page rasters already contain antialiased text at the requested device scale.
//! Do not run them through Img's aspect-fit and outward rounding again: even a
//! one-pixel stretch of the whole page filters every glyph a second time.

use gpui::{Corners, IntoElement, Pixels, RenderImage, Styled, canvas, px};
use std::sync::Arc;

pub(super) fn page_image(
    image: Arc<RenderImage>,
    width: f32,
    height: f32,
    radius: Pixels,
) -> impl IntoElement + Styled {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            if let Err(error) = window.kitab_paint_image_native(
                bounds,
                Corners::all(radius),
                image.clone(),
                0,
                false,
            ) {
                log::warn!("painting page raster: {error}");
            }
        },
    )
    .w(px(width))
    .h(px(height))
}

use crate::blit::FastDrawPixmap;
use tiny_skia::IntSize;

// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.
use crate::{cache::SvgrCache, render::TinySkiaPixmapMutExt};
use std::sync::Arc;

pub fn render(
    image: &usvgr::Image,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
    cache: &mut crate::cache::SvgrCache,
    pixmap_pool: &crate::cache::PixmapPool,
) {
    if image.visibility() != usvgr::Visibility::Visible {
        return;
    }

    render_inner(
        image.kind(),
        image.view_box(),
        transform,
        image.rendering_mode(),
        pixmap,
        cache,
        pixmap_pool,
    );
}

pub fn render_inner(
    image_kind: &usvgr::ImageKind,
    view_box: usvgr::ViewBox,
    transform: tiny_skia::Transform,
    #[allow(unused_variables)] rendering_mode: usvgr::ImageRendering,
    pixmap: &mut tiny_skia::PixmapMut,
    cache: &mut crate::cache::SvgrCache,
    pixmap_pool: &crate::cache::PixmapPool,
) {
    match image_kind {
        usvgr::ImageKind::SVG {
            ref tree,
            ref original_href,
        } => {
            render_vector(
                tree,
                original_href,
                &view_box,
                transform,
                pixmap,
                cache,
                pixmap_pool,
            );
        }
        usvgr::ImageKind::DATA(ref data) => {
            draw_raster(data, view_box, rendering_mode, transform, pixmap, cache);
        }
    }
}

fn render_vector(
    tree: &usvgr::Tree,
    original_href: &str,
    view_box: &usvgr::ViewBox,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
    cache: &mut crate::cache::SvgrCache,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Option<()> {
    let sub_pixmap = cache.with_subpixmap_cache(
        &original_href,
        transform,
        pixmap_pool,
        IntSize::from_wh(pixmap.width(), pixmap.height()).unwrap(),
        |mut sub_pixmap, _| {
            let img_size = tree.size().to_int_size();
            let (ts, clip) = crate::geom::view_box_to_transform_with_clip(view_box, img_size);

            let source_transform = transform;
            let transform = transform.pre_concat(ts);
            let ctx = crate::render::Context::new_from_pixmap(&sub_pixmap);

            let pixmap_mut = &mut sub_pixmap.as_mut();
            crate::render(
                tree,
                transform,
                pixmap_mut,
                &mut SvgrCache::none(),
                pixmap_pool,
                &ctx,
            );

            if let Some(mask) =
                clip.and_then(|clip| pixmap_mut.create_rect_mask(source_transform, clip.to_rect()))
            {
                pixmap_mut.apply_mask(&mask);
            }

            Some(sub_pixmap)
        },
    )?;

    pixmap.fast_draw_pixmap(
        0,
        0,
        sub_pixmap.as_ref(),
        &tiny_skia::PixmapPaint::default(),
        tiny_skia::Transform::identity(),
        None,
    );

    Some(())
}

/// Calculates an image rect depending on the provided view box.
fn image_rect(view_box: &usvgr::ViewBox, img_size: tiny_skia::IntSize) -> tiny_skia::NonZeroRect {
    let new_size = crate::geom::fit_view_box(img_size.to_size(), view_box);
    let (x, y) = usvgr::utils::aligned_pos(
        view_box.aspect.align,
        view_box.rect.x(),
        view_box.rect.y(),
        view_box.rect.width() - new_size.width(),
        view_box.rect.height() - new_size.height(),
    );

    new_size.to_non_zero_rect(x, y)
}

pub fn draw_raster(
    img: &Arc<usvgr::PreloadedImageData>,
    view_box: usvgr::ViewBox,
    rendering_mode: usvgr::ImageRendering,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
    cache: &mut SvgrCache,
) -> Option<()> {
    let raster = tiny_skia::PixmapRef::from_bytes(&img.data, img.width, img.height)?;

    let img_size = tiny_skia::IntSize::from_wh(raster.width(), raster.height())?;
    let rect = image_rect(&view_box, img_size);

    let ts = tiny_skia::Transform::from_row(
        rect.width() / raster.width() as f32,
        0.0,
        0.0,
        rect.height() / raster.height() as f32,
        rect.x(),
        rect.y(),
    );

    let mut quality = tiny_skia::FilterQuality::Bicubic;
    if rendering_mode == usvgr::ImageRendering::OptimizeSpeed {
        quality = tiny_skia::FilterQuality::Nearest;
    }

    // The bicubic filter reads 4x4 source pixels around each sample. Below half size it
    // skips source pixels, which shows as moire and shimmer. An image drawn smaller than
    // that is first averaged down by a power of two, and the filter does the rest.
    let reduced = (quality != tiny_skia::FilterQuality::Nearest)
        .then(|| reduction_shift(ts, transform))
        .flatten()
        .and_then(|shift| reduced_image(img, raster, shift, cache.images.as_mut()));
    let (source, source_ts) = match reduced.as_deref() {
        Some((pixmap, shift)) => {
            let factor = (1u32 << shift) as f32;
            (pixmap.as_ref(), ts.pre_scale(factor, factor))
        }
        None => (raster, ts),
    };

    let pattern =
        tiny_skia::Pattern::new(source, tiny_skia::SpreadMode::Pad, quality, 1.0, source_ts);
    let mut paint = tiny_skia::Paint::default();
    paint.shader = pattern;

    if let Some(images) = cache.images.as_mut() {
        if draw_resampled(
            img, &view_box, rect, ts, quality, &paint, transform, pixmap, images,
        )
        .is_some()
        {
            return Some(());
        }
    }

    let mask = if view_box.aspect.slice {
        pixmap.create_rect_mask(transform, view_box.rect.to_rect())
    } else {
        None
    };

    pixmap.fill_rect(rect.to_rect(), &paint, transform, mask.as_ref());

    Some(())
}

/// How many times an image drawn with `ts` and `transform` is halved before it is
/// filtered: the filter then scales it by a factor in `(0.5, 1]`. `None` at half size
/// and above, where the filter alone reads every source pixel.
fn reduction_shift(ts: tiny_skia::Transform, transform: tiny_skia::Transform) -> Option<u32> {
    let scale_x = ts.sx * transform.sx.hypot(transform.ky);
    let scale_y = ts.sy * transform.kx.hypot(transform.sy);
    // The less reduced axis decides, so no axis loses detail the filter would keep.
    let scale = scale_x.max(scale_y);
    if !(scale > 0.0 && scale < 0.5) {
        return None;
    }

    // `scale * 2^shift` is in `(0.5, 1]`.
    let shift = (-scale.log2()).floor() as u32;
    Some(shift.clamp(1, MAX_REDUCTION_SHIFT))
}

/// `box_reduce` sums a block in `u32`: `255 * 4^12` still fits.
const MAX_REDUCTION_SHIFT: u32 = 12;

/// The image averaged down by `2^shift` and that shift. The shift is lower when the
/// image is too small to be halved that often.
///
/// With a cache the reduced image is kept from the second time it is needed, so an image
/// drawn once (a video frame) is not kept. `None` for an image that is too large to keep:
/// averaging it for every draw costs more than drawing it, so it is drawn as it is.
fn reduced_image(
    img: &Arc<usvgr::PreloadedImageData>,
    raster: tiny_skia::PixmapRef,
    shift: u32,
    images: Option<&mut crate::cache::ImageResampleCache>,
) -> Option<Arc<(tiny_skia::Pixmap, u32)>> {
    use std::hash::{Hash, Hasher};

    let max_shift = raster.width().min(raster.height()).max(1).ilog2();
    let shift = shift.min(max_shift);
    if shift == 0 {
        return None;
    }

    let Some(images) = images else {
        return Some(Arc::new((box_reduce(raster, shift)?, shift)));
    };
    let factor = 1usize << shift;
    let reduced_bytes = (raster.width() as usize).div_ceil(factor)
        * (raster.height() as usize).div_ceil(factor)
        * 4;
    if reduced_bytes > crate::cache::ImageResampleCache::MAX_REDUCED_BYTES {
        return None;
    }

    let mut hasher = usvgr::ahash::AHasher::default();
    img.id.hash(&mut hasher);
    (
        Arc::as_ptr(img) as usize,
        img.data.as_ptr() as usize,
        img.data.len(),
        img.width,
        img.height,
        shift,
    )
        .hash(&mut hasher);
    let key = hasher.finish();

    if let Some(reduced) = images.reduced(key) {
        return Some(reduced);
    }
    let reduced = Arc::new((box_reduce(raster, shift)?, shift));
    if images.reduced_before(key) {
        images.insert_reduced(key, reduced.clone());
    }
    Some(reduced)
}

/// Averages blocks of `2^shift` by `2^shift` premultiplied pixels. Blocks cut by the
/// right and bottom edge average the pixels they have.
fn box_reduce(src: tiny_skia::PixmapRef, shift: u32) -> Option<tiny_skia::Pixmap> {
    let factor = 1usize << shift;
    let (src_w, src_h) = (src.width() as usize, src.height() as usize);
    let (dst_w, dst_h) = (src_w.div_ceil(factor), src_h.div_ceil(factor));
    let mut dst = tiny_skia::Pixmap::new(dst_w as u32, dst_h as u32)?;

    let full_w = src_w / factor;
    let src_data = src.data();
    let mut sums = vec![0u32; dst_w * 4];

    for (dst_y, dst_row) in dst.data_mut().chunks_exact_mut(dst_w * 4).enumerate() {
        let rows = factor.min(src_h - dst_y * factor);
        sums.fill(0);
        for src_row in src_data[dst_y * factor * src_w * 4..]
            .chunks_exact(src_w * 4)
            .take(rows)
        {
            for (sum, block) in sums.chunks_exact_mut(4).zip(src_row.chunks(factor * 4)) {
                for pixel in block.chunks_exact(4) {
                    sum[0] += pixel[0] as u32;
                    sum[1] += pixel[1] as u32;
                    sum[2] += pixel[2] as u32;
                    sum[3] += pixel[3] as u32;
                }
            }
        }

        if rows == factor {
            let round = 1u32 << (2 * shift - 1);
            for (out, sum) in dst_row[..full_w * 4].iter_mut().zip(&sums) {
                *out = ((sum + round) >> (2 * shift)) as u8;
            }
        }
        let first_partial = if rows == factor { full_w } else { 0 };
        for x in first_partial..dst_w {
            let count = (rows * factor.min(src_w - x * factor)) as u32;
            for channel in 0..4 {
                dst_row[x * 4 + channel] = ((sums[x * 4 + channel] + count / 2) / count) as u8;
            }
        }
    }

    Some(dst)
}

/// Draws an image that is drawn at the same size and sub-pixel position as before from
/// its resampled copy. Returns `None` when the image has to be drawn directly: its
/// transform rotates or skews it, it is not on the canvas or it was not drawn like this
/// recently.
#[allow(clippy::too_many_arguments)]
fn draw_resampled(
    img: &Arc<usvgr::PreloadedImageData>,
    view_box: &usvgr::ViewBox,
    rect: tiny_skia::NonZeroRect,
    ts: tiny_skia::Transform,
    quality: tiny_skia::FilterQuality,
    paint: &tiny_skia::Paint,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
    images: &mut crate::cache::ImageResampleCache,
) -> Option<()> {
    use std::hash::{Hash, Hasher};

    if transform.kx != 0.0 || transform.ky != 0.0 || transform.sx <= 0.0 || transform.sy <= 0.0 {
        return None;
    }

    let clip = view_box.aspect.slice.then(|| view_box.rect.to_rect());
    let mut bounds = rect.to_rect().transform(transform)?;
    if let Some(clip) = clip {
        bounds = bounds.intersect(&clip.transform(transform)?)?;
    }

    // Only the part on the canvas is resampled.
    let left = bounds.left().floor().max(0.0);
    let top = bounds.top().floor().max(0.0);
    let right = bounds.right().ceil().min(pixmap.width() as f32);
    let bottom = bounds.bottom().ceil().min(pixmap.height() as f32);
    if left >= right || top >= bottom {
        return None;
    }
    let width = (right - left) as u32;
    let height = (bottom - top) as u32;

    // The resampled pixels only depend on where the image lands relative to a whole pixel.
    let local = tiny_skia::Transform::from_translate(-left, -top).pre_concat(transform);

    let mut hasher = usvgr::ahash::AHasher::default();
    img.id.hash(&mut hasher);
    (
        Arc::as_ptr(img) as usize,
        img.data.len(),
        img.width,
        img.height,
    )
        .hash(&mut hasher);
    (width, height, quality as u8, view_box.aspect.slice).hash(&mut hasher);
    for value in [
        local.sx, local.sy, local.tx, local.ty, ts.sx, ts.sy, ts.tx, ts.ty,
    ] {
        value.to_bits().hash(&mut hasher);
    }
    if let Some(clip) = clip {
        for value in [clip.x(), clip.y(), clip.width(), clip.height()] {
            value.to_bits().hash(&mut hasher);
        }
    }
    let key = hasher.finish();

    if images.get(key).is_none() {
        if !images.seen_before(key) {
            return None;
        }

        let mut resampled = tiny_skia::Pixmap::new(width, height)?;
        let mut resampled_mut = resampled.as_mut();
        let mask = clip.and_then(|clip| resampled_mut.create_rect_mask(local, clip));
        resampled_mut.fill_rect(rect.to_rect(), paint, local, mask.as_ref());
        images.insert(key, resampled);
    }
    let resampled = images.get(key)?;

    pixmap.fast_draw_pixmap(
        left as i32,
        top as i32,
        resampled.as_ref(),
        &tiny_skia::PixmapPaint::default(),
        tiny_skia::Transform::identity(),
        None,
    );

    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shift_for(scale: f32) -> Option<u32> {
        reduction_shift(
            tiny_skia::Transform::from_scale(scale, scale),
            tiny_skia::Transform::identity(),
        )
    }

    #[test]
    fn images_are_reduced_below_half_size_only() {
        assert_eq!(shift_for(2.0), None);
        assert_eq!(shift_for(1.0), None);
        assert_eq!(shift_for(0.5), None);
        assert_eq!(shift_for(0.49), Some(1));
        assert_eq!(shift_for(0.26), Some(1));
        assert_eq!(shift_for(0.25), Some(2));
        assert_eq!(shift_for(0.125), Some(3));
        assert_eq!(shift_for(0.1), Some(3));
        assert_eq!(shift_for(0.0), None);
        assert_eq!(shift_for(f32::NAN), None);
        assert_eq!(shift_for(1e-9), Some(MAX_REDUCTION_SHIFT));
    }

    #[test]
    fn a_reduced_image_is_kept_when_it_is_needed_again() {
        let img = Arc::new(usvgr::PreloadedImageData {
            data: vec![255u8; 64 * 64 * 4].into(),
            width: 64,
            height: 64,
            id: "kept".to_owned(),
        });
        let raster = tiny_skia::PixmapRef::from_bytes(&img.data, 64, 64).unwrap();
        let mut images = crate::cache::ImageResampleCache::default();

        let first = reduced_image(&img, raster, 1, Some(&mut images)).unwrap();
        let second = reduced_image(&img, raster, 1, Some(&mut images)).unwrap();
        let third = reduced_image(&img, raster, 1, Some(&mut images)).unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(Arc::ptr_eq(&second, &third));
        assert_eq!((third.0.width(), third.1), (32, 1));
        // Another level of the same image is another entry.
        let quarter = reduced_image(&img, raster, 2, Some(&mut images)).unwrap();
        assert_eq!((quarter.0.width(), quarter.1), (16, 2));
    }

    #[test]
    fn the_less_reduced_axis_decides() {
        let shift = |sx, sy| {
            reduction_shift(
                tiny_skia::Transform::from_scale(sx, sy),
                tiny_skia::Transform::identity(),
            )
        };
        assert_eq!(shift(0.1, 0.6), None);
        assert_eq!(shift(0.1, 0.3), Some(1));
        // The canvas transform counts, a rotation does not change the scale.
        assert_eq!(
            reduction_shift(
                tiny_skia::Transform::from_scale(0.8, 0.8),
                tiny_skia::Transform::from_scale(0.5, 0.5),
            ),
            Some(1)
        );
        assert_eq!(
            reduction_shift(
                tiny_skia::Transform::from_scale(0.2, 0.2),
                tiny_skia::Transform::from_rotate(30.0),
            ),
            Some(2)
        );
    }

    #[test]
    fn box_reduce_averages_blocks() {
        // 5x3 pixels, the value of every channel is the pixel index times 10.
        let data: Vec<u8> = (0..15u8).flat_map(|i| [i * 10; 4]).collect();
        let src = tiny_skia::PixmapRef::from_bytes(&data, 5, 3).unwrap();

        let reduced = box_reduce(src, 1).unwrap();
        assert_eq!((reduced.width(), reduced.height()), (3, 2));
        let values: Vec<u8> = reduced.data().chunks_exact(4).map(|p| p[0]).collect();
        // Full blocks, then the blocks cut by the right and the bottom edge.
        assert_eq!(values, [30, 50, 65, 105, 125, 140]);
        assert!(reduced.data().chunks_exact(4).all(|p| p == [p[0]; 4]));

        let reduced = box_reduce(src, 2).unwrap();
        assert_eq!((reduced.width(), reduced.height()), (2, 1));
        let values: Vec<u8> = reduced.data().chunks_exact(4).map(|p| p[0]).collect();
        assert_eq!(values, [65, 90]);
    }

    #[test]
    fn a_reduced_image_is_drawn_like_its_source() {
        // A flat image stays flat at every size, also across the level change at 1/4.
        let data = [40u8, 80, 120, 255].repeat(64 * 64);
        let img = Arc::new(usvgr::PreloadedImageData {
            data: data.into(),
            width: 64,
            height: 64,
            id: "flat".to_owned(),
        });

        for size in [31.0, 16.0, 15.0, 7.0] {
            let mut pixmap = tiny_skia::Pixmap::new(32, 32).unwrap();
            let view_box = usvgr::ViewBox {
                rect: usvgr::NonZeroRect::from_xywh(0.0, 0.0, size, size).unwrap(),
                aspect: usvgr::AspectRatio::default(),
            };
            let mut cache = SvgrCache::new(0);
            for _ in 0..3 {
                draw_raster(
                    &img,
                    view_box,
                    usvgr::ImageRendering::OptimizeQuality,
                    tiny_skia::Transform::identity(),
                    &mut pixmap.as_mut(),
                    &mut cache,
                );
            }
            let inside = pixmap.pixel(3, 3).unwrap();
            assert_eq!(
                (inside.red(), inside.green(), inside.blue(), inside.alpha()),
                (40, 80, 120, 255),
                "size {size}"
            );
            assert_eq!(pixmap.pixel(31, 31).unwrap().alpha(), 0, "size {size}");
        }
    }
}

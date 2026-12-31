use crate::blit::FastDrawPixmap;
use tiny_skia::IntSize;

// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.
use crate::{cache::SvgrCache, render::TinySkiaPixmapMutExt};
use std::sync::Arc;

mod cubic;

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
            draw_raster(
                data,
                view_box,
                rendering_mode,
                transform,
                pixmap,
                cache,
                None,
            );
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
        &(original_href, view_box),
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
    visible: Option<tiny_skia::IntRect>,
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

    // An image already at device resolution needs neither a resampled copy
    // in each worker's cache nor a trip through the pattern shader.
    let device = transform.pre_concat(ts);
    if !view_box.aspect.slice
        && !device.has_scale()
        && !device.has_skew()
        && device.tx.fract() == 0.0
        && device.ty.fract() == 0.0
        && device.tx >= 0.0
        && device.ty >= 0.0
        && device.tx <= pixmap.width() as f32
        && device.ty <= pixmap.height() as f32
        // Far away from the origin the edges round differently.
        && rect.to_rect().transform(transform)
            == tiny_skia::Rect::from_xywh(
                device.tx,
                device.ty,
                raster.width() as f32,
                raster.height() as f32,
            )
    {
        pixmap.fast_draw_pixmap(
            device.tx as i32,
            device.ty as i32,
            raster,
            &tiny_skia::PixmapPaint::default(),
            tiny_skia::Transform::identity(),
            None,
        );
        return Some(());
    }

    let target = match cache.images {
        Some(_) => ResampleTarget::new(img, &view_box, rect, ts, quality, transform, pixmap),
        None => None,
    };
    if let (Some(target), Some(images)) = (&target, cache.images.as_mut()) {
        if let Some(resampled) = images.get(target.key, img) {
            target.draw(resampled, pixmap);
            return Some(());
        }
    }

    // The bicubic filter reads 4x4 source pixels around each sample. Below half size it
    // skips source pixels, which shows as moire and shimmer. An image drawn smaller than
    // that is first averaged down by a power of two, and the filter does the rest.
    // An image drawn from its resampled copy above does not need its source.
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

    let raster = Raster {
        source,
        source_ts,
        quality,
        rect: rect.to_rect(),
        clip: view_box.aspect.slice.then(|| view_box.rect.to_rect()),
    };

    if let (Some(target), Some(images)) = (&target, cache.images.as_mut()) {
        if images.seen_before(target.key) {
            if let Some(mut resampled) = tiny_skia::Pixmap::new(target.width, target.height) {
                raster.draw(&mut resampled.as_mut(), target.local, None);
                target.draw(images.insert(target.key, img, resampled), pixmap);
                return Some(());
            }
        }
    }

    raster.draw(pixmap, transform, visible);
    Some(())
}

struct Raster<'a> {
    source: tiny_skia::PixmapRef<'a>,
    source_ts: tiny_skia::Transform,
    quality: tiny_skia::FilterQuality,
    rect: tiny_skia::Rect,
    clip: Option<tiny_skia::Rect>,
}

impl Raster<'_> {
    fn draw(
        &self,
        pixmap: &mut tiny_skia::PixmapMut,
        transform: tiny_skia::Transform,
        visible: Option<tiny_skia::IntRect>,
    ) {
        if self.draw_scaled(pixmap, transform, visible).is_some() {
            return;
        }
        let paint = tiny_skia::Paint {
            shader: tiny_skia::Pattern::new(
                self.source,
                tiny_skia::SpreadMode::Pad,
                self.quality,
                1.0,
                self.source_ts,
            ),
            ..Default::default()
        };
        let mask = self
            .clip
            .and_then(|r| pixmap.create_rect_mask(transform, r));
        if self
            .draw_transformed(pixmap, transform, mask.as_ref())
            .is_some()
        {
            return;
        }
        pixmap.fill_rect(self.rect, &paint, transform, mask.as_ref());
    }

    /// Samples rotated, skewed and flipped images without the pipeline of tiny-skia,
    /// which still decides how much of every pixel is covered.
    fn draw_transformed(
        &self,
        pixmap: &mut tiny_skia::PixmapMut,
        transform: tiny_skia::Transform,
        mask: Option<&tiny_skia::Mask>,
    ) -> Option<()> {
        let (width, height) = (pixmap.width() as f32, pixmap.height() as f32);
        // tiny-skia tiles larger canvases, and has other code for plain rectangles.
        if self.quality != tiny_skia::FilterQuality::Bicubic
            || transform.is_identity()
            || width.max(height) >= 8192.0
            // It wraps the index of a pixel at 32 bits.
            || u64::from(self.source.width()) * u64::from(self.source.height()) > 1 << 32
        {
            return None;
        }
        let inverse = transform.pre_concat(self.source_ts).invert()?;
        if inverse.is_identity() || inverse.is_translate() {
            return None;
        }
        // Coordinates that fit f32 with bits to spare for the fraction.
        const LIMIT: f32 = (1 << 20) as f32;
        let reach = |x: f32, y: f32, t: f32| x.abs() * width + y.abs() * height + t.abs();
        if !(reach(inverse.sx, inverse.kx, inverse.tx) < LIMIT
            && reach(inverse.ky, inverse.sy, inverse.ty) < LIMIT)
        {
            return None;
        }

        let path = tiny_skia::PathBuilder::from_rect(self.rect).transform(transform)?;
        let bounds = path.bounds();
        // Moving a path that is clipped to the canvas changes how its edges round. One that
        // is inside moves towards zero, which is exact.
        let inside = bounds.left() >= 1.0
            && bounds.top() >= 1.0
            && bounds.right() <= width - 1.0
            && bounds.bottom() <= height - 1.0;
        let bounds = if inside {
            tiny_skia::IntRect::from_ltrb(
                bounds.left().floor() as i32 - 1,
                bounds.top().floor() as i32 - 1,
                bounds.right().ceil() as i32 + 1,
                bounds.bottom().ceil() as i32 + 1,
            )?
        } else {
            tiny_skia::IntRect::from_xywh(0, 0, pixmap.width(), pixmap.height())?
        };
        // Looking for the pixels of a thin diagonal or a barely visible image costs more
        // than drawing them.
        if visible_area(self.rect, transform, width, height)
            < bounds.width() as f32 * bounds.height() as f32 / 16.0
        {
            return None;
        }

        let origin =
            tiny_skia::Transform::from_translate(-(bounds.left() as f32), -(bounds.top() as f32));
        let mut coverage = tiny_skia::Mask::new(bounds.width(), bounds.height())?;
        coverage.fill_path(
            &path.transform(origin)?,
            tiny_skia::FillRule::Winding,
            true,
            tiny_skia::Transform::identity(),
        );
        cubic::draw_covered(
            pixmap,
            self.source,
            bounds,
            inverse,
            coverage.data(),
            mask.map(|mask| mask.data()),
        );
        Some(())
    }

    /// Fast sampling on fully covered pixels. Let the path rasterizer handle
    /// rotated/skewed images, fractional edges and large tiled canvases.
    fn draw_scaled(
        &self,
        pixmap: &mut tiny_skia::PixmapMut,
        transform: tiny_skia::Transform,
        visible: Option<tiny_skia::IntRect>,
    ) -> Option<()> {
        if self.quality != tiny_skia::FilterQuality::Bicubic
            || transform.has_skew()
            || transform.sx <= 0.0
            || transform.sy <= 0.0
            || pixmap.width().max(pixmap.height()) >= 8192
            || self.source.width().max(self.source.height()) >= 1 << 20
        {
            return None;
        }
        let device = transform.pre_concat(self.source_ts);
        let inverse = device.invert()?;
        if !inverse.has_scale() || !inverse.is_finite() {
            return None;
        }
        let canvas =
            tiny_skia::Rect::from_xywh(0.0, 0.0, pixmap.width() as f32, pixmap.height() as f32)?;
        let bounds = self.rect.transform(transform)?;
        // tiny-skia does not draw a path that is too large for its fixed point edges.
        const LIMIT: f32 = (1 << 20) as f32;
        if bounds.left() < -LIMIT
            || bounds.top() < -LIMIT
            || bounds.right() > LIMIT
            || bounds.bottom() > LIMIT
        {
            return None;
        }
        let mut bounds = bounds.intersect(&canvas)?;
        if let Some(clip) = self.clip {
            bounds = bounds.intersect(&clip.transform(transform)?)?;
        }
        if let Some(visible) = visible {
            bounds = bounds.intersect(&visible.to_rect())?;
        }
        // Keep two full pixels alongside a fractional edge. tiny-skia
        // quantizes coverage to 1/256 and handles one-pixel strips
        // differently. A tiny fraction can round away entirely.
        let inset = |v: f32| if v.fract() == 0.0 { 0 } else { 2 };
        let rect = tiny_skia::IntRect::from_ltrb(
            bounds.left().ceil() as i32 + inset(bounds.left()),
            bounds.top().ceil() as i32 + inset(bounds.top()),
            bounds.right().floor() as i32 - inset(bounds.right()),
            bounds.bottom().floor() as i32 - inset(bounds.bottom()),
        )?;
        if rect.to_rect() != bounds {
            // An SVG slice can have its own independent fractional mask.
            if self.clip.is_some() || rect.width() < 16 || rect.height() < 16 {
                return None;
            }
            let paint = tiny_skia::Paint {
                shader: tiny_skia::Pattern::new(
                    self.source,
                    tiny_skia::SpreadMode::Pad,
                    self.quality,
                    1.0,
                    device,
                ),
                ..Default::default()
            };
            let inner = rect.to_rect();
            // tiny-skia uses different antialiasing for transformed paths
            // and device-space rectangles. Preserve that choice at the edges.
            if !transform.is_identity() {
                let mut border = tiny_skia::PathBuilder::new();
                border.push_rect(bounds);
                border.push_rect(inner);
                pixmap.fill_path(
                    &border.finish()?,
                    &paint,
                    tiny_skia::FillRule::EvenOdd,
                    tiny_skia::Transform::identity(),
                    None,
                );
            } else {
                let (l, t, r, b) = (bounds.left(), bounds.top(), bounds.right(), bounds.bottom());
                for (x0, y0, x1, y1) in [
                    (l, t, r, inner.top()),
                    (l, inner.bottom(), r, b),
                    (l, inner.top(), inner.left(), inner.bottom()),
                    (inner.right(), inner.top(), r, inner.bottom()),
                ] {
                    if x0 < x1 && y0 < y1 {
                        let band = tiny_skia::Rect::from_ltrb(x0, y0, x1, y1)?;
                        pixmap.fill_rect(band, &paint, tiny_skia::Transform::identity(), None);
                    }
                }
            }
        }
        cubic::draw(pixmap, self.source, rect, inverse);
        Some(())
    }
}

/// How many times an image drawn with `ts` and `transform` is halved before it is
/// filtered: the filter then scales it by a factor in `(0.5, 1]`. `None` at half size
/// and above, where the filter alone reads every source pixel.
fn reduction_shift(ts: tiny_skia::Transform, transform: tiny_skia::Transform) -> Option<u32> {
    // The image pixel grid to the canvas: `transform` after the scale of `ts`.
    let (a, b) = (transform.sx * ts.sx, transform.ky * ts.sx);
    let (c, d) = (transform.kx * ts.sy, transform.sy * ts.sy);
    // The less reduced direction decides, so no direction loses detail the filter would
    // keep. That is the largest singular value: the longer axis of a scaled or rotated
    // image, and the longer diagonal of a skewed one.
    let (x, y) = (a * a + b * b, c * c + d * d);
    let scale = ((x + y + (x - y).hypot(2.0 * (a * c + b * d))) / 2.0).sqrt();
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

    #[cfg(test)]
    REDUCTIONS.set(REDUCTIONS.get() + 1);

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

    if let Some(reduced) = images.reduced(key, img) {
        return Some(reduced);
    }
    let reduced = Arc::new((box_reduce(raster, shift)?, shift));
    if images.reduced_before(key) {
        images.insert_reduced(key, img, reduced.clone());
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

/// Where an image lands on the canvas and the key of its resampled copy: the image at
/// that size and sub-pixel position.
struct ResampleTarget {
    key: u64,
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    /// The canvas transform relative to `left` and `top`.
    local: tiny_skia::Transform,
}

impl ResampleTarget {
    /// `None` when the image has to be drawn directly: its transform rotates or skews it
    /// or it is not on the canvas.
    fn new(
        img: &Arc<usvgr::PreloadedImageData>,
        view_box: &usvgr::ViewBox,
        rect: tiny_skia::NonZeroRect,
        ts: tiny_skia::Transform,
        quality: tiny_skia::FilterQuality,
        transform: tiny_skia::Transform,
        pixmap: &tiny_skia::PixmapMut,
    ) -> Option<Self> {
        use std::hash::{Hash, Hasher};

        if transform.kx != 0.0 || transform.ky != 0.0 || transform.sx <= 0.0 || transform.sy <= 0.0
        {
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

        Some(Self {
            key: hasher.finish(),
            left: left as i32,
            top: top as i32,
            width,
            height,
            local,
        })
    }

    fn draw(&self, resampled: &tiny_skia::Pixmap, pixmap: &mut tiny_skia::PixmapMut) {
        pixmap.fast_draw_pixmap(
            self.left,
            self.top,
            resampled.as_ref(),
            &tiny_skia::PixmapPaint::default(),
            tiny_skia::Transform::identity(),
            None,
        );
    }
}

#[cfg(test)]
thread_local! {
    /// Calls of `reduced_image` on this thread.
    static REDUCTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The area of the transformed `rect` that is on the canvas.
fn visible_area(
    rect: tiny_skia::Rect,
    transform: tiny_skia::Transform,
    width: f32,
    height: f32,
) -> f32 {
    let mut points = [
        tiny_skia::Point::from_xy(rect.left(), rect.top()),
        tiny_skia::Point::from_xy(rect.right(), rect.top()),
        tiny_skia::Point::from_xy(rect.right(), rect.bottom()),
        tiny_skia::Point::from_xy(rect.left(), rect.bottom()),
    ];
    transform.map_points(&mut points);
    // Cut the shape at each side of the canvas. Every cut adds at most one corner.
    let mut shape: Vec<(f32, f32)> = points.iter().map(|p| (p.x, p.y)).collect();
    let sides: [fn(f32, f32, f32, f32) -> f32; 4] = [
        |x, _, _, _| x,
        |_, y, _, _| y,
        |x, _, width, _| width - x,
        |_, y, _, height| height - y,
    ];
    for inside in sides {
        let mut cut = Vec::with_capacity(8);
        for (i, &b) in shape.iter().enumerate() {
            let a = shape[(i + shape.len() - 1) % shape.len()];
            let (da, db) = (
                inside(a.0, a.1, width, height),
                inside(b.0, b.1, width, height),
            );
            if (da < 0.0) != (db < 0.0) {
                let t = da / (da - db);
                cut.push((a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t));
            }
            if db >= 0.0 {
                cut.push(b);
            }
        }
        shape = cut;
    }
    let mut area = 0.0;
    for (i, b) in shape.iter().enumerate() {
        let a = shape[(i + shape.len() - 1) % shape.len()];
        area += a.0 * b.1 - b.0 * a.1;
    }
    area.abs() / 2.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaled_images_keep_fractional_edge_coverage() {
        use tiny_skia::{FilterQuality, Paint, Pattern, Pixmap, Rect, SpreadMode, Transform};

        let mut seed = 17_u32;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut src = Pixmap::new(66, 35).unwrap();
        let mut dst = Pixmap::new(97, 65).unwrap();
        for image in [&mut src, &mut dst] {
            for pixel in image.data_mut().chunks_exact_mut(4) {
                pixel.copy_from_slice(&random().to_ne_bytes());
                for c in 0..3 {
                    pixel[c] = pixel[c].min(pixel[3]);
                }
            }
        }
        for i in 0..301 {
            let mut number = || (random() % 1024) as f32 / 1024.0;
            let rect = Rect::from_xywh(
                number() * 20.0 - 10.0,
                number() * 20.0 - 10.0,
                55.0 + number() * 55.0,
                40.0 + number() * 40.0,
            )
            .unwrap();
            // The last row nearly coincides with a pixel boundary. A
            // one-row strip changes the coverage of the bottom corners.
            let rect = if i == 300 {
                Rect::from_ltrb(4.27972, 11.875, 81.65735, 44.000874).unwrap()
            } else {
                rect
            };
            let ts = if i % 2 == 0 {
                Transform::identity()
            } else {
                Transform::from_scale(0.8 + number(), 0.8 + number()).post_translate(0.32, 0.9)
            };
            let source_ts = Transform::from_scale(rect.width() / 66.0, rect.height() / 35.0)
                .post_translate(rect.left(), rect.top());
            let quality = FilterQuality::Bicubic;
            let paint = Paint {
                shader: Pattern::new(src.as_ref(), SpreadMode::Pad, quality, 1.0, source_ts),
                ..Default::default()
            };
            let mut expected = dst.clone();
            expected.fill_rect(rect, &paint, ts, None);
            let raster = Raster {
                rect,
                quality,
                source_ts,
                source: src.as_ref(),
                clip: None,
            };
            let mut actual = dst.clone();
            raster.draw_scaled(&mut actual.as_mut(), ts, None).unwrap();
            for (j, (a, b)) in actual.pixels().iter().zip(expected.pixels()).enumerate() {
                assert_eq!(a, b, "pixel {},{} in {rect:?} / {ts:?}", j % 97, j / 97);
            }
        }
    }

    #[test]
    fn rotated_images_match_tiny_skia() {
        use tiny_skia::{FilterQuality, Paint, Pattern, Pixmap, Rect, SpreadMode, Transform};

        let mut seed = 71_u32;
        let mut random = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut compared = 0;
        for i in 0..400 {
            let (w, h) = (1 + random() % 90, 1 + random() % 70);
            let mut src = Pixmap::new(w, h).unwrap();
            let mut dst = Pixmap::new(211, 157).unwrap();
            for (image, opaque) in [(&mut src, i % 3 == 0), (&mut dst, false)] {
                for pixel in image.data_mut().chunks_exact_mut(4) {
                    pixel.copy_from_slice(&random().to_ne_bytes());
                    pixel[3] |= if opaque { 255 } else { 0 };
                    for c in 0..3 {
                        pixel[c] = pixel[c].min(pixel[3]);
                    }
                }
            }
            let mut number =
                |from: f32, to: f32| from + (to - from) * (random() % 4096) as f32 / 4096.0;
            let rect = Rect::from_xywh(
                number(-30.0, 30.0),
                number(-30.0, 30.0),
                number(20.0, 150.0),
                number(20.0, 150.0),
            )
            .unwrap();
            let angle = [90.0, 180.0, 270.0, 45.0].get(i % 9).copied();
            let ts =
                Transform::from_rotate_at(angle.unwrap_or_else(|| number(0.0, 360.0)), 60.0, 60.0)
                    .pre_scale(if i % 5 == 0 { -1.0 } else { 1.0 }, number(0.3, 2.0))
                    .post_translate(number(-40.0, 90.0), number(-40.0, 90.0));
            let source_ts =
                Transform::from_scale(rect.width() / w as f32, rect.height() / h as f32)
                    .post_translate(rect.left(), rect.top());
            let clip = Rect::from_xywh(5.3, -8.1, 47.7, 60.2).filter(|_| i % 4 == 0);
            let quality = FilterQuality::Bicubic;
            let paint = Paint {
                shader: Pattern::new(src.as_ref(), SpreadMode::Pad, quality, 1.0, source_ts),
                ..Default::default()
            };
            let mask = clip.and_then(|clip| dst.as_mut().create_rect_mask(ts, clip));
            let mut expected = dst.clone();
            expected.fill_rect(rect, &paint, ts, mask.as_ref());
            let raster = Raster {
                rect,
                quality,
                source_ts,
                source: src.as_ref(),
                clip,
            };
            let mut actual = dst.clone();
            let drawn = raster.draw_transformed(&mut actual.as_mut(), ts, mask.as_ref());
            if drawn.is_none() {
                // Little of it is on the canvas.
                assert!(actual == dst);
                continue;
            }
            compared += 1;
            for (j, (a, b)) in actual.pixels().iter().zip(expected.pixels()).enumerate() {
                assert_eq!(
                    a,
                    b,
                    "{i}: pixel {},{} in {rect:?} / {ts:?}",
                    j % 211,
                    j / 211
                );
            }
        }
        assert!(compared > 250);
    }

    #[test]
    fn a_rotated_image_is_drawn_to_a_larger_buffer() {
        use tiny_skia::{PixmapMut, Transform};

        let source = tiny_skia::Pixmap::new(1, 1).unwrap();
        let raster = Raster {
            rect: tiny_skia::Rect::from_xywh(0.0, 0.0, 1.0, 1.0).unwrap(),
            quality: tiny_skia::FilterQuality::Bicubic,
            source_ts: Transform::identity(),
            source: source.as_ref(),
            clip: None,
        };
        let mut buffer = [0; 5];
        let mut canvas = PixmapMut::from_bytes(&mut buffer, 1, 1).unwrap();
        // Outside of the canvas, and over it.
        for (tx, drawn) in [(3.0, false), (1.0, true)] {
            let transform = Transform::from_row(-1.0, 0.0, 0.0, 1.0, tx, 0.0);
            let result = raster.draw_transformed(&mut canvas, transform, None);
            assert_eq!(result.is_some(), drawn);
        }
    }

    #[test]
    fn the_visible_area_is_cut_at_the_canvas() {
        use tiny_skia::Transform;

        let corner = Transform::from_row(1.0, 1.0, -1.0, 1.0, -1152.0, -3200.0);
        for (size, transform, expected) in [
            (100.0, Transform::from_translate(10.0, 10.0), 10000.0),
            (100.0, Transform::from_translate(-50.0, 2110.0), 2500.0),
            (
                9000.0,
                Transform::from_translate(-9.0, -9.0),
                3840.0 * 2160.0,
            ),
            // Only the bounding box is over the canvas.
            (2048.0, corner, 0.0),
        ] {
            let rect = tiny_skia::Rect::from_xywh(0.0, 0.0, size, size).unwrap();
            let area = visible_area(rect, transform, 3840.0, 2160.0);
            assert!(
                (area - expected).abs() <= expected * 1e-5,
                "{area} {expected}"
            );
        }
    }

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

    fn flat_image(id: &str, size: u32, value: u8) -> Arc<usvgr::PreloadedImageData> {
        Arc::new(usvgr::PreloadedImageData {
            data: vec![value; (size * size * 4) as usize].into(),
            width: size,
            height: size,
            id: id.to_owned(),
        })
    }

    #[test]
    fn a_new_image_with_a_reused_id_is_not_drawn_from_the_old_one() {
        // Every frame is a new image with the id and the size of the one before, which
        // was freed: the allocator hands out the same addresses again.
        let mut images = crate::cache::ImageResampleCache::default();
        for frame in 0..50u8 {
            let img = flat_image("frame", 64, frame);
            let raster = tiny_skia::PixmapRef::from_bytes(&img.data, 64, 64).unwrap();
            for _ in 0..3 {
                let reduced = reduced_image(&img, raster, 1, Some(&mut images)).unwrap();
                assert_eq!(reduced.0.data()[0], frame);
            }
        }

        let view_box = usvgr::ViewBox {
            rect: usvgr::NonZeroRect::from_xywh(0.0, 0.0, 16.0, 16.0).unwrap(),
            aspect: usvgr::AspectRatio::default(),
        };
        let mut cache = SvgrCache::new(0);
        for frame in 0..50u8 {
            // Opaque, so the value is the same premultiplied.
            let mut img = flat_image("frame", 64, frame);
            for pixel in Arc::get_mut(&mut img)
                .unwrap()
                .data
                .to_mut()
                .chunks_exact_mut(4)
            {
                pixel[3] = 255;
            }
            for _ in 0..3 {
                let mut pixmap = tiny_skia::Pixmap::new(16, 16).unwrap();
                draw_raster(
                    &img,
                    view_box,
                    usvgr::ImageRendering::OptimizeQuality,
                    tiny_skia::Transform::identity(),
                    &mut pixmap.as_mut(),
                    &mut cache,
                    None,
                );
                assert_eq!(pixmap.pixel(8, 8).unwrap().red(), frame);
            }
        }
    }

    #[test]
    fn an_image_drawn_from_its_resampled_copy_is_not_reduced() {
        let img = flat_image("fixed", 64, 255);
        let view_box = usvgr::ViewBox {
            rect: usvgr::NonZeroRect::from_xywh(0.0, 0.0, 16.0, 16.0).unwrap(),
            aspect: usvgr::AspectRatio::default(),
        };
        let mut cache = SvgrCache::new(0);
        let mut pixmap = tiny_skia::Pixmap::new(16, 16).unwrap();
        let mut draw = |cache: &mut SvgrCache| {
            let before = REDUCTIONS.get();
            draw_raster(
                &img,
                view_box,
                usvgr::ImageRendering::OptimizeQuality,
                tiny_skia::Transform::identity(),
                &mut pixmap.as_mut(),
                cache,
                None,
            );
            REDUCTIONS.get() - before
        };

        // The first two draws need the reduced image, the second one keeps what it
        // resampled from it.
        assert_eq!(draw(&mut cache), 1);
        assert_eq!(draw(&mut cache), 1);
        for _ in 0..5 {
            assert_eq!(draw(&mut cache), 0);
        }
    }

    #[test]
    fn many_images_in_a_frame_are_all_kept() {
        let imgs: Vec<_> = (0..200)
            .map(|i| flat_image(&format!("grid-{i}"), 8, 255))
            .collect();
        let mut images = crate::cache::ImageResampleCache::default();
        let frame = |images: &mut crate::cache::ImageResampleCache| -> Vec<_> {
            imgs.iter()
                .map(|img| {
                    let raster = tiny_skia::PixmapRef::from_bytes(&img.data, 8, 8).unwrap();
                    reduced_image(img, raster, 1, Some(images)).unwrap()
                })
                .collect()
        };

        frame(&mut images);
        let second = frame(&mut images);
        let third = frame(&mut images);
        assert!(second.iter().zip(&third).all(|(a, b)| Arc::ptr_eq(a, b)));
    }

    #[test]
    fn a_skewed_image_is_not_reduced_below_its_longest_stretch() {
        // Both columns are 0.48 long, but the diagonal is drawn at 0.68 of its size.
        let skewed = tiny_skia::Transform::from_row(0.34, 0.34, 0.34, 0.34001, 0.0, 0.0);
        assert_eq!(
            reduction_shift(tiny_skia::Transform::identity(), skewed),
            None
        );
        // Sheared to a quarter of its size along one direction only.
        let sheared = tiny_skia::Transform::from_row(0.25, 0.0, 1.0, 0.25, 0.0, 0.0);
        assert_eq!(
            reduction_shift(tiny_skia::Transform::identity(), sheared),
            None
        );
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
                    None,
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

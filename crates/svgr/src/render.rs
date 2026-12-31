// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.

use crate::blit::FastDrawPixmap;
pub trait TinySkiaPixmapMutExt {
    fn create_rect_mask(
        &self,
        transform: tiny_skia::Transform,
        rect: tiny_skia::Rect,
    ) -> Option<tiny_skia::Mask>;
}

impl TinySkiaPixmapMutExt for tiny_skia::PixmapMut<'_> {
    fn create_rect_mask(
        &self,
        transform: tiny_skia::Transform,
        rect: tiny_skia::Rect,
    ) -> Option<tiny_skia::Mask> {
        let path = tiny_skia::PathBuilder::from_rect(rect);

        let mut mask = tiny_skia::Mask::new(self.width(), self.height())?;
        mask.fill_path(&path, tiny_skia::FillRule::Winding, true, transform);

        Some(mask)
    }
}

/// General context for the rendering.
pub struct Context {
    /// The max bounding box for the whole SVG.
    pub max_bbox: tiny_skia::IntRect,
}

impl Context {
    /// Default implementation of the max bounding box spans 2 times the size of the pixmap
    /// in every direction around it (5 times the pixmap size in total).
    pub fn new_from_pixmap(pixmap: &tiny_skia::Pixmap) -> Self {
        let max_bbox = max_filter_bbox(pixmap.width(), pixmap.height());

        Self { max_bbox }
    }

    /// Unsafe but faster max bbox which might cut some filters and masks.
    pub fn new_from_pixmap_unsafe(pixmap: &tiny_skia::Pixmap) -> Self {
        let max_bbox =
            tiny_skia::IntRect::from_xywh(0, 0, pixmap.width(), pixmap.height()).unwrap();

        Self { max_bbox }
    }
}

/// Computes the max bounding box (2x the size in every direction), clamping
/// instead of overflowing/panicking for huge sizes.
fn max_filter_bbox(width: u32, height: u32) -> tiny_skia::IntRect {
    tiny_skia::IntRect::from_xywh(
        i32::try_from(width).unwrap_or(i32::MAX).saturating_mul(-2),
        i32::try_from(height).unwrap_or(i32::MAX).saturating_mul(-2),
        width.saturating_mul(5),
        height.saturating_mul(5),
    )
    .unwrap_or_else(|| {
        tiny_skia::IntRect::from_ltrb(i32::MIN / 2, i32::MIN / 2, i32::MAX / 2, i32::MAX / 2)
            .unwrap()
    })
}

/// Converts a filter group bounding box to an integer rect.
///
/// Same as `NonZeroRect::to_int_rect`, but returns `None` instead of panicking when the
/// rect doesn't fit into `IntRect`.
fn filter_ibbox(bbox: tiny_skia::NonZeroRect) -> Option<tiny_skia::IntRect> {
    tiny_skia::IntRect::from_xywh(
        bbox.x().floor() as i32,
        bbox.y().floor() as i32,
        bbox.width().ceil().max(1.0) as u32,
        bbox.height().ceil().max(1.0) as u32,
    )
}

pub fn render_nodes(
    parent: &usvgr::Group,
    ctx: &Context,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
    cache: &mut crate::cache::SvgrCache,
    pixmap_pool: &crate::cache::PixmapPool,
) {
    // A video viewport often shows only a small part of a scaled frame.
    // Skip hidden samples without moving the origin of the image shader.
    if let (Some(clip), [], [usvgr::Node::Image(image)]) =
        (parent.clip_path(), parent.filters(), parent.children())
    {
        if let (usvgr::ImageKind::DATA(data), Some(bounds)) =
            (image.kind(), crate::clip::pixel_rect(clip, transform))
        {
            if image.visibility() == usvgr::Visibility::Visible {
                crate::image::draw_raster(
                    data,
                    image.view_box(),
                    image.rendering_mode(),
                    transform,
                    pixmap,
                    cache,
                    Some(bounds),
                );
            }
            return;
        }
    }
    for node in parent.children() {
        render_node(node, ctx, transform, pixmap, cache, pixmap_pool);
    }
}

pub fn render_node(
    node: &usvgr::Node,
    ctx: &Context,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
    cache: &mut crate::cache::SvgrCache,
    pixmap_pool: &crate::cache::PixmapPool,
) {
    match node {
        usvgr::Node::Group(ref group) => {
            render_group(group, ctx, transform, pixmap, cache, pixmap_pool);
        }
        usvgr::Node::Path(ref path) => {
            crate::path::render(
                path,
                tiny_skia::BlendMode::SourceOver,
                ctx,
                transform,
                pixmap,
                cache,
                pixmap_pool,
            );
        }
        // Only produced with `usvgr::Options::fast_shapes`, which renderers that draw shapes
        // natively enable; the outline is built here on demand.
        usvgr::Node::FastShape(ref shape) => {
            if let Some(path) = shape.to_path() {
                crate::path::render(
                    &path,
                    tiny_skia::BlendMode::SourceOver,
                    ctx,
                    transform,
                    pixmap,
                    cache,
                    pixmap_pool,
                );
            }
        }
        usvgr::Node::Image(ref image) => {
            crate::image::render(image, transform, pixmap, cache, pixmap_pool);
        }
        usvgr::Node::Text(ref text) => {
            render_group(text.flattened(), ctx, transform, pixmap, cache, pixmap_pool);
        }
    }
}

fn render_group(
    group: &usvgr::Group,
    ctx: &Context,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
    cache: &mut crate::cache::SvgrCache,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Option<()> {
    // Opacity is applied after the group's filters and mask. A completely
    // transparent animation layer needs neither pixels nor a cache entry.
    if group.opacity().get() == 0.0 {
        return Some(());
    }
    let final_transform = transform.pre_concat(group.transform());

    // Check if this is a static group that can benefit from caching
    if let Some(static_hash) = group.static_hash() {
        if cache.has_static_cache() {
            // Check if already cached
            if let Some(cached) = cache.get_static(static_hash) {
                draw_cached_static_group(group, cached, ctx, transform, pixmap);
                return Some(());
            }

            render_and_cache_static_group(
                group,
                static_hash,
                ctx,
                transform,
                pixmap,
                cache,
                pixmap_pool,
            )?;

            return Some(());
        }
    }

    // Non-static or small group - use original rendering path
    if !group.should_isolate() {
        render_nodes(group, ctx, final_transform, pixmap, cache, pixmap_pool);
    } else {
        render_isolated_group(group, ctx, transform, pixmap, cache, pixmap_pool)?;
    }

    Some(())
}

/// Converts a group bbox into an integer one, expanding each side outwards by 2px
/// to make sure that anti-aliased pixels would not be clipped.
///
/// Uses checked arithmetic, so huge/overflowing bboxes yield `None` instead of panicking.
fn expand_layer_bbox(bbox: tiny_skia::NonZeroRect) -> Option<tiny_skia::IntRect> {
    tiny_skia::IntRect::from_xywh(
        (bbox.x().floor() as i32).checked_sub(2)?,
        (bbox.y().floor() as i32).checked_sub(2)?,
        (bbox.width().ceil() as u32).checked_add(4)?,
        (bbox.height().ceil() as u32).checked_add(4)?,
    )
}

/// An isolated layer is invisible outside its clip. Bound the temporary
/// canvas by the clip *before* drawing large backgrounds and making a mask.
/// Filters run before the clip and may need pixels outside of it.
fn layer_bounds(
    group: &usvgr::Group,
    transform: tiny_skia::Transform,
) -> Option<tiny_skia::IntRect> {
    let bbox = group.layer_bounding_box().transform(transform)?;
    let (bounds, visible) = if group.filters().is_empty() {
        (expand_layer_bbox(bbox)?, clip_bounds(group, transform))
    } else {
        (filter_ibbox(bbox)?, filter_bounds(group, transform))
    };
    let Some(visible) = visible else {
        return Some(bounds);
    };
    // tiny-skia draws in tiles above this size, which rounds edges differently.
    if bounds.width().max(bounds.height()) > 8191 || !is_precise(transform) {
        return Some(bounds);
    }
    // Moving the sampling origin changes subpixel rounding, even for the
    // curved edge of a clip over a tiled pattern. Only trim right and bottom.
    let tight = bounds.intersect(&visible)?;
    tiny_skia::IntRect::from_ltrb(bounds.left(), bounds.top(), tight.right(), tight.bottom())
}

/// `f32` cannot hold the subpixel position of a large offset, so content can be drawn
/// pixels away from where its bounds are.
fn is_precise(transform: tiny_skia::Transform) -> bool {
    transform.tx.abs().max(transform.ty.abs()) < 65536.0
}

fn clip_bounds(
    group: &usvgr::Group,
    transform: tiny_skia::Transform,
) -> Option<tiny_skia::IntRect> {
    let clip = group.clip_path()?;
    // Cutting into a path or mask can change how curves are subdivided.
    if group.mask().is_some() || clip.clip_path().is_some() || transform.has_skew() {
        return None;
    }
    // The cache tells embedded SVGs apart by the size of the layer.
    let is_raster = matches!(
        group.children(),
        [usvgr::Node::Image(image)] if matches!(image.kind(), usvgr::ImageKind::DATA(_))
    );
    if !is_raster && (transform.has_scale() || !is_pattern_layer(group)) {
        return None;
    }
    // Synthetic viewport clips can lack object bounds. Their placeholder
    // layer bounds are 1x1, so use only a nonempty stroke bounding box.
    clip.root().stroke_bounding_box().to_non_zero_rect()?;
    // A path that does not fit the canvas is subdivided differently. Its control points
    // count, and they can be outside of the bounding box.
    let mut bounds: Option<tiny_skia::Rect> = None;
    for child in clip.root().children() {
        let usvgr::Node::Path(path) = child else {
            return None;
        };
        let path = path.data().bounds();
        bounds = Some(match bounds {
            Some(b) => tiny_skia::Rect::from_ltrb(
                b.left().min(path.left()),
                b.top().min(path.top()),
                b.right().max(path.right()),
                b.bottom().max(path.bottom()),
            )?,
            None => path,
        });
    }
    let bounds = bounds?.to_non_zero_rect()?;
    let transform = transform.pre_concat(clip.transform());
    if !is_precise(transform) {
        return None;
    }
    expand_layer_bbox(bounds.transform(transform)?)
}

// A tiled background can cover many times the canvas behind a small clip.
fn is_pattern_layer(group: &usvgr::Group) -> bool {
    match group.children() {
        [usvgr::Node::Path(path)] => {
            path.stroke().is_none()
                && crate::geom::as_rect(path.data()).is_some()
                && path.fill().is_some_and(|fill| {
                    matches!(fill.paint(), usvgr::Paint::Pattern(p) if p.transform().is_identity())
                })
        }
        [usvgr::Node::Group(child)]
            if !child.should_isolate()
                && !child.transform().has_scale()
                && !child.transform().has_skew() =>
        {
            is_pattern_layer(child)
        }
        _ => false,
    }
}

/// The area that has to stay in a cropped layer to draw `group` like in a larger one: with
/// the control points of curves, as tiny-skia subdivides a path that does not fit the
/// canvas differently. `None` for content that can draw outside of its bounding box.
fn uncut_bounds(group: &usvgr::Group, transform: tiny_skia::Transform) -> Option<tiny_skia::Rect> {
    let mut bounds: Option<tiny_skia::Rect> = None;
    for node in group.children() {
        let (rect, transform) = match node {
            usvgr::Node::Path(path) => (path_bounds(path)?, transform),
            usvgr::Node::FastShape(shape) => (path_bounds(shape.path())?, transform),
            // The glyphs. Other groups can have filters of their own.
            usvgr::Node::Text(text) => {
                let glyphs = text.flattened();
                let transform = transform.pre_concat(glyphs.transform());
                (
                    glyph_bounds(glyphs, transform)?,
                    tiny_skia::Transform::identity(),
                )
            }
            // A sliced image is larger than its view box, and an embedded SVG can be.
            usvgr::Node::Image(image)
                if matches!(image.kind(), usvgr::ImageKind::DATA(_))
                    && !image.view_box().aspect.slice =>
            {
                (image.view_box().rect.to_rect(), transform)
            }
            usvgr::Node::Image(_) | usvgr::Node::Group(_) => return None,
        };
        bounds = join(bounds, rect.transform(transform)?);
    }
    bounds
}

fn glyph_bounds(group: &usvgr::Group, transform: tiny_skia::Transform) -> Option<tiny_skia::Rect> {
    if !is_precise(transform) {
        return None;
    }
    let mut bounds: Option<tiny_skia::Rect> = None;
    for node in group.children() {
        let rect = match node {
            usvgr::Node::Path(path) => path_bounds(path)?.transform(transform)?,
            usvgr::Node::Group(group) if !group.should_isolate() => {
                glyph_bounds(group, transform.pre_concat(group.transform()))?
            }
            _ => return None,
        };
        bounds = join(bounds, rect);
    }
    bounds
}

/// `None` for dashes, the stroke bounding box does not include their caps.
fn path_bounds(path: &usvgr::Path) -> Option<tiny_skia::Rect> {
    let bounds = path.data().bounds();
    let Some(stroke) = path.stroke() else {
        return Some(bounds);
    };
    if stroke.dasharray().is_some() {
        return None;
    }
    // The outline of a curve has control points outside of the stroke. The bounding box is
    // of an unscaled path, which can lack the miters of short segments.
    let reach = stroke.width().get() * (stroke.miterlimit().get() / 2.0).max(2.0);
    join(bounds.outset(reach, reach), path.stroke_bounding_box())
}

fn join(a: Option<tiny_skia::Rect>, b: tiny_skia::Rect) -> Option<tiny_skia::Rect> {
    let Some(a) = a else {
        return Some(b);
    };
    tiny_skia::Rect::from_ltrb(
        a.left().min(b.left()),
        a.top().min(b.top()),
        a.right().max(b.right()),
        a.bottom().max(b.bottom()),
    )
}

/// Some filters specify a canvas-sized region even for small inputs.
fn filter_bounds(
    group: &usvgr::Group,
    transform: tiny_skia::Transform,
) -> Option<tiny_skia::IntRect> {
    let [filter] = group.filters() else {
        return None;
    };
    // They are applied to the filtered layer and can have curves too.
    if group.clip_path().is_some() || group.mask().is_some() {
        return None;
    }
    let (pad_x, pad_y) = crate::filter::padding(filter, transform)?;
    let source = uncut_bounds(group, transform)?.to_non_zero_rect()?;
    expand_layer_bbox(source)?.make_outset(pad_x, pad_y)
}

/// Render a static group to a sub-pixmap and cache it
fn render_and_cache_static_group(
    group: &usvgr::Group,
    static_hash: u64,
    ctx: &Context,
    parent_transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
    cache: &mut crate::cache::SvgrCache,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Option<()> {
    // Render at canvas scale (final_transform) rather than parent-local space.
    // The old approach rendered at parent-local scale then drew back with a
    // draw_transform that included the viewbox scale (e.g. 0.333x), causing
    // bilinear downscaling of the large sub-pixmap and making its rectangular
    // boundary visible as a blurred box. Matching render_isolated_group's
    // approach (render at canvas scale, draw back at integer position with
    // identity transform) eliminates both artifacts.
    let final_transform = parent_transform.pre_concat(group.transform());
    let final_ibbox = layer_bounds(group, final_transform)?;
    let final_ibbox = crate::geom::fit_to_rect(final_ibbox, ctx.max_bbox)?;

    // Allocate sub-pixmap sized to the canvas-space bounding box.
    let mut sub_pixmap = pixmap_pool.take_or_allocate(final_ibbox.width(), final_ibbox.height())?;

    // Shift so that final_ibbox.top-left maps to (0,0) in the sub-pixmap,
    // then apply the full canvas-scale transform (parent + group).
    let render_transform =
        tiny_skia::Transform::from_translate(-(final_ibbox.x() as f32), -(final_ibbox.y() as f32))
            .pre_concat(final_transform);

    // Render children to sub-pixmap
    render_nodes(
        group,
        ctx,
        render_transform,
        &mut sub_pixmap.as_mut(),
        cache,
        pixmap_pool,
    );

    // Apply group effects (filters, clip-path, mask) if any
    if group.should_isolate() {
        apply_group_effects(
            group,
            render_transform,
            &mut sub_pixmap,
            cache,
            ctx,
            pixmap_pool,
        );
    }

    // Store in static cache (permanent, no eviction)
    cache.insert_static(static_hash, sub_pixmap);

    // Draw from cache
    if let Some(cached) = cache.get_static(static_hash) {
        draw_cached_static_group(group, cached, ctx, parent_transform, pixmap);
    }

    Some(())
}

/// Draw a cached static group to the target pixmap
fn draw_cached_static_group(
    group: &usvgr::Group,
    cached: &tiny_skia::Pixmap,
    ctx: &Context,
    parent_transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
) {
    // Recompute the canvas-space bounding box exactly as it was at render time
    // so we know where to place the cached sub-pixmap.
    let final_transform = parent_transform.pre_concat(group.transform());
    let Some(final_ibbox) = layer_bounds(group, final_transform) else {
        return;
    };
    let Some(final_ibbox) = crate::geom::fit_to_rect(final_ibbox, ctx.max_bbox) else {
        return;
    };

    let paint = tiny_skia::PixmapPaint {
        opacity: group.opacity().get(),
        blend_mode: convert_blend_mode(group.blend_mode()),
        quality: tiny_skia::FilterQuality::Bilinear,
    };

    // The sub-pixmap was rendered at canvas scale with final_ibbox.top-left at (0,0).
    // Draw it back at the integer canvas position with identity transform — no downscaling,
    // no bilinear filtering artifacts from the viewbox scale.
    pixmap.fast_draw_pixmap(
        final_ibbox.x(),
        final_ibbox.y(),
        cached.as_ref(),
        &paint,
        tiny_skia::Transform::identity(),
        None,
    );
}

fn render_isolated_group(
    group: &usvgr::Group,
    ctx: &Context,
    parent_transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
    cache: &mut crate::cache::SvgrCache,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Option<()> {
    // For LRU cache, we include transform in the key since we're caching at final transform
    let final_transform = parent_transform.pre_concat(group.transform());
    let final_ibbox = layer_bounds(group, final_transform)?;
    let unclipped_ibbox = final_ibbox;
    let final_ibbox = crate::geom::fit_to_rect(final_ibbox, ctx.max_bbox)?;

    let render_transform_in_subpixmap =
        tiny_skia::Transform::from_translate(-(final_ibbox.x() as f32), -(final_ibbox.y() as f32))
            .pre_concat(final_transform);

    if !group.filters().is_empty()
        && final_ibbox == unclipped_ibbox
        && cache.layers.is_some()
        && crate::cache::LayerCache::admits(final_ibbox.size())
    {
        if let Some(key) = layer_cache_key(group, final_transform) {
            return render_layer_cached(
                group,
                ctx,
                key,
                final_transform,
                final_ibbox,
                render_transform_in_subpixmap,
                pixmap,
                cache,
                pixmap_pool,
            );
        }
    }

    let sub_pixmap = cache.with_subpixmap_cache(
        group,
        final_transform,
        pixmap_pool,
        final_ibbox.size(),
        |mut sub_pixmap, cache| {
            render_nodes(
                group,
                ctx,
                render_transform_in_subpixmap,
                &mut sub_pixmap.as_mut(),
                cache,
                pixmap_pool,
            );

            apply_group_effects(
                group,
                render_transform_in_subpixmap,
                &mut sub_pixmap,
                cache,
                ctx,
                pixmap_pool,
            );

            Some(sub_pixmap)
        },
    )?;

    let paint = tiny_skia::PixmapPaint {
        opacity: group.opacity().get(),
        blend_mode: convert_blend_mode(group.blend_mode()),
        quality: tiny_skia::FilterQuality::Bilinear,
    };

    pixmap.fast_draw_pixmap(
        final_ibbox.x(),
        final_ibbox.y(),
        sub_pixmap.as_ref(),
        &paint,
        tiny_skia::Transform::identity(),
        None,
    );

    Some(())
}

/// Identifies what a filtered group renders independently of where it is drawn: its
/// content, the scale/rotation part of the transform and, unless only blurs are applied,
/// the sub-pixel part of the translation. Moving content by whole pixels (any distance for
/// blurred content) can then reuse the layer, which is what animated glows, shadows and
/// bokeh do on every frame.
struct LayerKey {
    key: u64,
    /// Blurred content is reused at other sub-pixel offsets with bilinear filtering.
    smooth: bool,
}

fn layer_cache_key(group: &usvgr::Group, transform: tiny_skia::Transform) -> Option<LayerKey> {
    use std::hash::{Hash, Hasher};

    let mut hasher = usvgr::ahash::AHasher::default();
    group.content_hash(&mut hasher)?;
    for value in [transform.sx, transform.kx, transform.ky, transform.sy] {
        value.to_bits().hash(&mut hasher);
    }

    let scale = transform
        .sx
        .hypot(transform.ky)
        .min(transform.kx.hypot(transform.sy));
    let smooth = group.blend_mode() == usvgr::BlendMode::Normal
        && group.filters().iter().all(|filter| {
            filter
                .primitives()
                .iter()
                .all(|primitive| match primitive.kind() {
                    usvgr::filter::Kind::GaussianBlur(blur) => {
                        blur.std_dev_x().get().min(blur.std_dev_y().get()) * scale >= 1.5
                    }
                    _ => false,
                })
        });
    smooth.hash(&mut hasher);
    if !smooth {
        transform.tx.fract().to_bits().hash(&mut hasher);
        transform.ty.fract().to_bits().hash(&mut hasher);
    }

    Some(LayerKey {
        key: hasher.finish(),
        smooth,
    })
}

#[allow(clippy::too_many_arguments)]
fn render_layer_cached(
    group: &usvgr::Group,
    ctx: &Context,
    LayerKey { key, smooth }: LayerKey,
    final_transform: tiny_skia::Transform,
    final_ibbox: tiny_skia::IntRect,
    render_transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
    cache: &mut crate::cache::SvgrCache,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Option<()> {
    let paint = tiny_skia::PixmapPaint {
        opacity: group.opacity().get(),
        blend_mode: convert_blend_mode(group.blend_mode()),
        quality: tiny_skia::FilterQuality::Bilinear,
    };

    let cached = cache.layers.as_mut()?.get(key).map(|layer| {
        let x = layer.origin.0 as f32 + (final_transform.tx - layer.translation.0);
        let y = layer.origin.1 as f32 + (final_transform.ty - layer.translation.1);
        if smooth {
            crate::blit::source_over_translated(pixmap, x, y, layer.pixmap.as_ref(), paint.opacity);
        } else {
            pixmap.fast_draw_pixmap(
                x.round() as i32,
                y.round() as i32,
                layer.pixmap.as_ref(),
                &paint,
                tiny_skia::Transform::identity(),
                None,
            );
        }
    });
    if cached.is_some() {
        return Some(());
    }

    let mut sub_pixmap = tiny_skia::Pixmap::new(final_ibbox.width(), final_ibbox.height())?;
    render_nodes(
        group,
        ctx,
        render_transform,
        &mut sub_pixmap.as_mut(),
        cache,
        pixmap_pool,
    );
    apply_group_effects(
        group,
        render_transform,
        &mut sub_pixmap,
        cache,
        ctx,
        pixmap_pool,
    );

    pixmap.fast_draw_pixmap(
        final_ibbox.x(),
        final_ibbox.y(),
        sub_pixmap.as_ref(),
        &paint,
        tiny_skia::Transform::identity(),
        None,
    );

    cache.layers.as_mut()?.insert(
        key,
        crate::cache::CachedLayer {
            pixmap: sub_pixmap,
            origin: (final_ibbox.x(), final_ibbox.y()),
            translation: (final_transform.tx, final_transform.ty),
        },
    );

    Some(())
}

/// Apply filters, clip-paths, and masks to a rendered group
fn apply_group_effects(
    group: &usvgr::Group,
    transform: tiny_skia::Transform,
    sub_pixmap: &mut tiny_skia::Pixmap,
    cache: &mut crate::cache::SvgrCache,
    ctx: &Context,
    pixmap_pool: &crate::cache::PixmapPool,
) {
    // Apply filters
    if !group.filters().is_empty() {
        for filter in group.filters() {
            crate::filter::apply(filter, transform, sub_pixmap, cache, pixmap_pool);
        }
    }

    // Apply clip path
    if let Some(clip_path) = group.clip_path() {
        crate::clip::apply(clip_path, transform, sub_pixmap, cache, pixmap_pool);
    }

    // Apply mask
    if let Some(mask) = group.mask() {
        crate::mask::apply(mask, ctx, transform, sub_pixmap, cache, pixmap_pool);
    }
}

pub(crate) fn convert_blend_mode(mode: usvgr::BlendMode) -> tiny_skia::BlendMode {
    match mode {
        usvgr::BlendMode::Normal => tiny_skia::BlendMode::SourceOver,
        usvgr::BlendMode::Multiply => tiny_skia::BlendMode::Multiply,
        usvgr::BlendMode::Screen => tiny_skia::BlendMode::Screen,
        usvgr::BlendMode::Overlay => tiny_skia::BlendMode::Overlay,
        usvgr::BlendMode::Darken => tiny_skia::BlendMode::Darken,
        usvgr::BlendMode::Lighten => tiny_skia::BlendMode::Lighten,
        usvgr::BlendMode::ColorDodge => tiny_skia::BlendMode::ColorDodge,
        usvgr::BlendMode::ColorBurn => tiny_skia::BlendMode::ColorBurn,
        usvgr::BlendMode::HardLight => tiny_skia::BlendMode::HardLight,
        usvgr::BlendMode::SoftLight => tiny_skia::BlendMode::SoftLight,
        usvgr::BlendMode::Difference => tiny_skia::BlendMode::Difference,
        usvgr::BlendMode::Exclusion => tiny_skia::BlendMode::Exclusion,
        usvgr::BlendMode::Hue => tiny_skia::BlendMode::Hue,
        usvgr::BlendMode::Saturation => tiny_skia::BlendMode::Saturation,
        usvgr::BlendMode::Color => tiny_skia::BlendMode::Color,
        usvgr::BlendMode::Luminosity => tiny_skia::BlendMode::Luminosity,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn cropping_a_tiled_layer_preserves_the_origin_of_its_clip() {
        // Translating the circle into a tighter layer changes the coverage
        // of four pixels at its edge.
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="113" height="83">
            <clipPath id="c"><circle cx="34.173824" cy="17" r="25"/></clipPath>
            <pattern id="p" patternUnits="userSpaceOnUse" width="12" height="9">
                <circle r="7" cx="3" cy="5"/>
            </pattern>
            <g transform="translate(34.173824,17)" clip-path="url(#c)">
                <rect x="-130" y="-90" width="270" height="225" fill="url(#p)"/>
            </g>
        </svg>"#;
        let tree = usvgr::Tree::from_str(
            svg,
            &usvgr::Options::default(),
            #[cfg(feature = "text")]
            &usvgr::fontdb::Database::new(),
        )
        .unwrap();
        let [usvgr::Node::Group(group)] = tree.root().children() else {
            panic!("missing layer")
        };
        let ts = group.transform();
        let full =
            super::expand_layer_bbox(group.layer_bounding_box().transform(ts).unwrap()).unwrap();
        let cropped = super::layer_bounds(group, ts).unwrap();
        assert_eq!((cropped.left(), cropped.top()), (full.left(), full.top()));
        assert!(cropped.right() < full.right() && cropped.bottom() < full.bottom());
    }

    fn render(svg: &str) -> tiny_skia::Pixmap {
        let tree = usvgr::Tree::from_str(
            svg,
            &usvgr::Options::default(),
            #[cfg(feature = "text")]
            &usvgr::fontdb::Database::new(),
        )
        .unwrap();
        let size = tree.size().to_int_size();
        let mut pixmap = tiny_skia::Pixmap::new(size.width(), size.height()).unwrap();
        let ctx = crate::Context::new_from_pixmap(&pixmap);
        crate::render(
            &tree,
            tiny_skia::Transform::identity(),
            &mut pixmap.as_mut(),
            &mut crate::SvgrCache::none(),
            &crate::PixmapPool::new(),
            &ctx,
        );
        pixmap
    }

    #[test]
    fn a_filtered_layer_includes_the_caps_of_dashes() {
        let pixmap = render(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="120">
            <filter id="f" filterUnits="userSpaceOnUse" width="120" height="120"><feOffset/></filter>
            <path d="M20 20 L60 60 L20 100" fill="none" stroke="red" stroke-width="20"
                stroke-linejoin="bevel" stroke-linecap="square" stroke-dasharray="56 200"
                filter="url(#f)"/>
        </svg>"##,
        );
        assert_eq!(pixmap.pixel(71, 59).unwrap().alpha(), 255);
    }

    #[test]
    fn a_filter_clears_what_is_outside_of_a_primitive() {
        let pixmap = render(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="120">
            <filter id="a" filterUnits="userSpaceOnUse" x="0" y="0" width="10" height="10">
                <feGaussianBlur stdDeviation="0" width="12"/>
            </filter>
            <filter id="b" filterUnits="userSpaceOnUse" x="0" y="0" width="30" height="10">
                <feOffset/>
            </filter>
            <rect width="30" height="10" filter="url(#a) url(#b)"/>
        </svg>"##,
        );
        assert_eq!(pixmap.pixel(5, 5).unwrap().alpha(), 255);
        assert_eq!(pixmap.pixel(20, 5).unwrap().alpha(), 0);
    }

    #[test]
    fn a_filter_keeps_the_miter_of_a_short_segment() {
        let pixmap = render(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="256" height="256">
            <filter id="f" filterUnits="userSpaceOnUse" x="0" y="0" width="1" height="1">
                <feOffset/>
            </filter>
            <path transform="scale(256)" filter="url(#f)" d="M.125 .5 H.5 L.49995 .50001"
                fill="none" stroke="red" stroke-width=".0625" stroke-miterlimit="16"/>
        </svg>"##,
        );
        assert_eq!(pixmap.pixel(170, 122).unwrap().alpha(), 255);
    }

    #[test]
    fn a_filter_keeps_content_with_a_large_offset() {
        let pixmap = render(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="69" height="48">
            <filter id="f" filterUnits="userSpaceOnUse" x="268435200" y="24" width="384" height="16">
                <feOffset/>
            </filter>
            <rect transform="translate(-268435456 0)" x="268435456" y="24" width="32" height="16"
                filter="url(#f)"/>
        </svg>"##,
        );
        assert_eq!(pixmap.pixel(36, 30).unwrap().alpha(), 255);
    }

    #[test]
    fn a_huge_blur_does_not_panic() {
        render(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="120">
            <filter id="f"><feGaussianBlur stdDeviation="2000000000"/></filter>
            <rect width="16" height="16" filter="url(#f)"/>
        </svg>"##,
        );
    }

    #[test]
    fn max_filter_bbox_is_clamped() {
        let bbox = super::max_filter_bbox(u32::MAX, u32::MAX);
        assert_eq!(bbox.left(), i32::MIN / 2);
        assert_eq!(bbox.top(), i32::MIN / 2);
        assert_eq!(bbox.right(), i32::MAX / 2);
        assert_eq!(bbox.bottom(), i32::MAX / 2);
    }

    // Derived from https://github.com/servo/servo/issues/42258.
    #[test]
    fn filter_bbox_outside_int_rect() {
        let svg = r#"<svg filter="url(#f)"><filter id="f" x="2em"><feFlood/></filter><path d="M0 0H1e8V1"/></svg>"#;
        #[cfg(feature = "text")]
        let fontdb = usvgr::fontdb::Database::new();
        let tree = usvgr::Tree::from_str(
            svg,
            &usvgr::Options::default(),
            #[cfg(feature = "text")]
            &fontdb,
        )
        .unwrap();

        // Just make sure we don't panic, with and without caches.
        for mut cache in [crate::SvgrCache::none(), crate::SvgrCache::new(10)] {
            let pixmap = tiny_skia::Pixmap::new(1, 1).unwrap();
            for ctx in [
                super::Context::new_from_pixmap(&pixmap),
                super::Context::new_from_pixmap_unsafe(&pixmap),
            ] {
                let mut pixmap = pixmap.clone();
                crate::render(
                    &tree,
                    tiny_skia::Transform::identity(),
                    &mut pixmap.as_mut(),
                    &mut cache,
                    &crate::PixmapPool::new(),
                    &ctx,
                );
            }
        }
    }

    // https://github.com/dmtrKovalenko/fframes/issues/264
    #[test]
    fn nested_group_opacity_and_blend_mode_change_cached_layer() {
        fn render(svg: &str, cache: &mut crate::SvgrCache) -> tiny_skia::Pixmap {
            #[cfg(feature = "text")]
            let fontdb = usvgr::fontdb::Database::new();
            let tree = usvgr::Tree::from_str(
                svg,
                &usvgr::Options::default(),
                #[cfg(feature = "text")]
                &fontdb,
            )
            .unwrap();

            let mut pixmap = tiny_skia::Pixmap::new(40, 40).unwrap();
            pixmap.fill(tiny_skia::Color::WHITE);
            let ctx = super::Context::new_from_pixmap(&pixmap);
            crate::render(
                &tree,
                tiny_skia::Transform::identity(),
                &mut pixmap.as_mut(),
                cache,
                &crate::PixmapPool::new(),
                &ctx,
            );
            pixmap
        }

        let frame = |inner: &str| {
            format!(
                r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40">
                    <g transform="translate(10 10)" opacity="0.9">
                        <rect width="20" height="20" fill="red"/>
                        <g {inner}><rect width="20" height="20" fill="blue"/></g>
                    </g>
                </svg>"#
            )
        };

        // Frames of one video share a cache. Each must look like it does without one.
        let mut cache = crate::SvgrCache::new(10);
        for inner in [
            r#"opacity="0.75""#,
            r#"opacity="0.25""#,
            r#"opacity="0.25" style="mix-blend-mode:multiply""#,
        ] {
            let svg = frame(inner);
            let expected = render(&svg, &mut crate::SvgrCache::none());
            let cached = render(&svg, &mut cache);
            assert!(cached.data() == expected.data(), "stale layer for {inner}");
        }

        // The id of a gradient or a pattern stays the same when its content changes.
        for color in ["red", "lime"] {
            for (id, paint) in [
                (
                    "l",
                    format!(
                        r#"<linearGradient id="l"><stop stop-color="{color}"/><stop offset="1"/></linearGradient>"#
                    ),
                ),
                (
                    "r",
                    format!(
                        r#"<radialGradient id="r"><stop stop-color="{color}"/><stop offset="1"/></radialGradient>"#
                    ),
                ),
                (
                    "p",
                    format!(
                        r#"<pattern id="p" width="1" height="1"><rect width="9" height="9" fill="{color}"/></pattern>"#
                    ),
                ),
            ] {
                let svg = format!(
                    r#"<svg xmlns="http://www.w3.org/2000/svg" width="40" height="40">{paint}
                        <g opacity="0.9" fill="url(#{id})"><rect width="20" height="20"/><rect x="9" width="20" height="20"/></g>
                    </svg>"#
                );
                let expected = render(&svg, &mut crate::SvgrCache::none());
                let cached = render(&svg, &mut cache);
                assert!(cached.data() == expected.data(), "stale {color} {id}");
            }
        }
    }
}

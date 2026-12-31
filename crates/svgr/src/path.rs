// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.

use crate::render::Context;

pub fn render(
    path: &usvgr::Path,
    blend_mode: tiny_skia::BlendMode,
    ctx: &Context,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
    cache: &mut crate::cache::SvgrCache,
    pixmap_pool: &crate::cache::PixmapPool,
) {
    if path.visibility() != usvgr::Visibility::Visible {
        return;
    }

    if path.paint_order() == usvgr::PaintOrder::FillAndStroke {
        fill_path(path, blend_mode, ctx, transform, pixmap, cache, pixmap_pool);
        stroke_path(path, blend_mode, ctx, transform, pixmap, cache, pixmap_pool);
    } else {
        stroke_path(path, blend_mode, ctx, transform, pixmap, cache, pixmap_pool);
        fill_path(path, blend_mode, ctx, transform, pixmap, cache, pixmap_pool);
    }
}

pub fn fill_path(
    path: &usvgr::Path,
    blend_mode: tiny_skia::BlendMode,
    ctx: &Context,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
    cache: &mut crate::cache::SvgrCache,
    pixmap_pool: &crate::cache::PixmapPool,
) -> Option<()> {
    let fill = path.fill()?;

    // Horizontal and vertical lines cannot be filled. Skip.
    if path.data().bounds().width() == 0.0 || path.data().bounds().height() == 0.0 {
        return None;
    }

    let rule = match fill.rule() {
        usvgr::FillRule::NonZero => tiny_skia::FillRule::Winding,
        usvgr::FillRule::EvenOdd => tiny_skia::FillRule::EvenOdd,
    };

    // A full-screen, opaque gradient is the entire background, independent
    // of the destination. Cache its device pixels even when SVG percentages
    // prevent the macro from assigning a static hash. Hash the *resolved*
    // gradient (including stops); Paint's hash only identifies it by ID.
    if blend_mode == tiny_skia::BlendMode::SourceOver
        && fill.opacity() == usvgr::Opacity::ONE
        && matches!(
            fill.paint(),
            usvgr::Paint::LinearGradient(_) | usvgr::Paint::RadialGradient(_)
        )
        && cached_background(path, fill, transform, pixmap, cache, pixmap_pool).is_some()
    {
        return Some(());
    }

    let pattern_pixmap;
    let mut paint = tiny_skia::Paint::default();
    match fill.paint() {
        usvgr::Paint::Color(c) => {
            if blend_mode == tiny_skia::BlendMode::SourceOver
                && fill.opacity() == usvgr::Opacity::ONE
                && fill_solid_rect(path.data(), *c, transform, pixmap).is_some()
            {
                return Some(());
            }
            paint.set_color_rgba8(c.red, c.green, c.blue, fill.opacity().to_u8());
        }
        usvgr::Paint::LinearGradient(ref lg) => {
            paint.shader = convert_linear_gradient(lg, fill.opacity())?;
        }
        usvgr::Paint::RadialGradient(ref rg) => {
            paint.shader = convert_radial_gradient(rg, fill.opacity())?;
        }
        usvgr::Paint::Pattern(ref pattern) => {
            let (patt_pix, patt_ts) =
                render_pattern_pixmap(pattern, ctx, transform, cache, pixmap_pool)?;

            pattern_pixmap = patt_pix;

            // tiny-skia reads a pattern that is not scaled pixel by pixel
            let inverse = patt_ts.post_concat(transform).invert();
            if let Some(inverse) = inverse.filter(|ts| ts.is_identity() || ts.is_translate()) {
                let plain =
                    blend_mode == tiny_skia::BlendMode::SourceOver && fill.opacity().get() == 1.0;
                let tile = pattern_pixmap.as_ref();
                let anti_alias = path.rendering_mode().use_shape_antialiasing();
                if plain
                    && crate::blit::fill_tiled(
                        pixmap,
                        tile,
                        inverse,
                        path.data(),
                        rule,
                        anti_alias,
                        transform,
                    )
                    .is_some()
                {
                    return Some(());
                }
            }
            paint.shader = tiny_skia::Pattern::new(
                pattern_pixmap.as_ref(),
                tiny_skia::SpreadMode::Repeat,
                tiny_skia::FilterQuality::Bicubic,
                fill.opacity().get(),
                patt_ts,
            )
        }
    }
    paint.anti_alias = path.rendering_mode().use_shape_antialiasing();
    paint.blend_mode = blend_mode;

    pixmap.fill_path(path.data(), &paint, rule, transform, None);
    Some(())
}

// The antialiased path scanner still builds coverage spans when all pixels
// are fully covered. This is common for backgrounds and animated bars.
fn fill_solid_rect(
    path: &tiny_skia::Path,
    color: usvgr::Color,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
) -> Option<()> {
    let rect = crate::geom::pixel_rect(path, transform)?;
    let canvas = tiny_skia::IntRect::from_xywh(0, 0, pixmap.width(), pixmap.height())?;
    if let Some(rect) = rect.intersect(&canvas) {
        let pixel =
            tiny_skia::PremultipliedColorU8::from_rgba(color.red, color.green, color.blue, 255)?;
        let stride = canvas.width() as usize;
        let rows =
            &mut pixmap.pixels_mut()[rect.top() as usize * stride..rect.bottom() as usize * stride];
        if rect.width() == canvas.width() {
            rows.fill(pixel);
        } else {
            for row in rows.chunks_exact_mut(stride) {
                row[rect.left() as usize..rect.right() as usize].fill(pixel);
            }
        }
    }
    Some(())
}

#[cfg(test)]
#[test]
fn solid_pixel_rectangles_match_path_coverage() {
    use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, Rect, Transform};

    let color = usvgr::Color::new_rgb(13, 177, 235);
    let mut paint = Paint::default();
    paint.set_color_rgba8(color.red, color.green, color.blue, 255);
    let mut base = Pixmap::new(91, 57).unwrap();
    base.fill(Color::from_rgba8(240, 91, 13, 170));
    for x in [-40.0, 0.0, 30.0, 91.0] {
        for (w, h) in [(1.0, 1.0), (5.0, 31.0), (91.0, 57.0)] {
            let path = PathBuilder::from_rect(Rect::from_xywh(x, 0.0, w, h).unwrap());
            for ts in [
                Transform::identity(),
                Transform::from_row(2.0, 0.0, 0.0, 1.0, -3.0, 12.0),
            ] {
                let mut expected = base.clone();
                expected.fill_path(&path, &paint, FillRule::Winding, ts, None);
                let mut actual = base.clone();
                fill_solid_rect(&path, color, ts, &mut actual.as_mut()).unwrap();
                assert_eq!(actual.data(), expected.data());
            }
            assert!(fill_solid_rect(
                &path,
                color,
                Transform::from_translate(0.25, 0.0),
                &mut base.as_mut()
            )
            .is_none());
        }
    }
}

fn cached_background(
    path: &usvgr::Path,
    fill: &usvgr::Fill,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
    cache: &mut crate::cache::SvgrCache,
    pool: &crate::cache::PixmapPool,
) -> Option<()> {
    if transform.has_skew() {
        return None;
    }
    let size = tiny_skia::IntSize::from_wh(pixmap.width(), pixmap.height())?;
    if crate::geom::as_rect(path.data())?.transform(transform)? != size.to_int_rect(0, 0).to_rect()
    {
        return None;
    }
    let (key, stops) = match fill.paint() {
        usvgr::Paint::LinearGradient(g) => ((Some(g), None), g.stops()),
        // Outside of its cone a gradient with the focal circle not inside of the end
        // circle is transparent.
        usvgr::Paint::RadialGradient(g)
            if (g.fx() - g.cx()).hypot(g.fy() - g.cy()) + g.fr().get() < g.r().get() =>
        {
            ((None, Some(g)), g.stops())
        }
        _ => return None,
    };
    if stops.iter().any(|s| s.opacity() != usvgr::Opacity::ONE)
        || !cache.repeated_gradient(size, transform, &key)
    {
        return None;
    }
    let background = cache.with_subpixmap_cache(&key, transform, pool, size, |mut layer, _| {
        let shader = match fill.paint() {
            usvgr::Paint::LinearGradient(g) => convert_linear_gradient(g, fill.opacity())?,
            usvgr::Paint::RadialGradient(g) => convert_radial_gradient(g, fill.opacity())?,
            _ => return None,
        };
        let paint = tiny_skia::Paint {
            shader,
            anti_alias: path.rendering_mode().use_shape_antialiasing(),
            ..Default::default()
        };
        layer.fill_path(
            path.data(),
            &paint,
            tiny_skia::FillRule::Winding,
            transform,
            None,
        );
        layer
            .pixels()
            .iter()
            .all(|p| p.alpha() == 255)
            .then_some(layer)
    })?;
    // The slice of a borrowed pixmap can be longer than its pixels.
    let pixels = background.data();
    pixmap.data_mut()[..pixels.len()].copy_from_slice(pixels);
    Some(())
}

#[cfg(test)]
#[test]
fn changing_a_gradient_or_its_coverage_matches_a_cold_render() {
    use tiny_skia::{Color, Pixmap, Transform};

    let pool = crate::PixmapPool::new();
    let mut cache = crate::SvgrCache::new(4);
    for (stop, width, alpha) in [
        ("red", 37, 1.0),
        ("blue", 37, 1.0),
        ("blue", 37, 0.5),
        ("blue", 36, 1.0),
        ("red", 37, 1.0),
    ] {
        let svg = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="37" height="19">
                <linearGradient id="same">
                    <stop offset="0" stop-color="{stop}" stop-opacity="{alpha}"/>
                    <stop offset="1" stop-color="white"/>
                </linearGradient>
                <rect fill="url(#same)" width="{width}" height="19"/>
            </svg>"#
        );
        let tree = usvgr::Tree::from_str(
            &svg,
            &usvgr::Options::default(),
            #[cfg(feature = "text")]
            &usvgr::fontdb::Database::new(),
        )
        .unwrap();
        for background in [Color::WHITE, Color::BLACK, Color::TRANSPARENT] {
            let draw = |cache: &mut crate::SvgrCache| {
                let mut image = Pixmap::new(37, 19).unwrap();
                image.fill(background);
                let ctx = crate::Context::new_from_pixmap(&image);
                crate::render(
                    &tree,
                    Transform::identity(),
                    &mut image.as_mut(),
                    cache,
                    &pool,
                    &ctx,
                );
                image
            };
            let expected = draw(&mut crate::SvgrCache::none());
            let actual = draw(&mut cache);
            assert_eq!(actual.data(), expected.data());
        }
    }
}

fn stroke_path<'a>(
    path: &usvgr::Path,
    blend_mode: tiny_skia::BlendMode,
    ctx: &Context,
    transform: tiny_skia::Transform,
    pixmap: &mut tiny_skia::PixmapMut,
    cache: &mut crate::cache::SvgrCache,
    pixmap_pool: &'a crate::cache::PixmapPool,
) -> Option<()> {
    let stroke = path.stroke()?;
    let pattern_pixmap;
    let mut paint = tiny_skia::Paint::default();
    match stroke.paint() {
        usvgr::Paint::Color(c) => {
            paint.set_color_rgba8(c.red, c.green, c.blue, stroke.opacity().to_u8());
        }
        usvgr::Paint::LinearGradient(ref lg) => {
            paint.shader = convert_linear_gradient(lg, stroke.opacity())?;
        }
        usvgr::Paint::RadialGradient(ref rg) => {
            paint.shader = convert_radial_gradient(rg, stroke.opacity())?;
        }
        usvgr::Paint::Pattern(ref pattern) => {
            let (patt_pix, patt_ts) =
                render_pattern_pixmap(pattern, ctx, transform, cache, pixmap_pool)?;

            pattern_pixmap = patt_pix;
            paint.shader = tiny_skia::Pattern::new(
                pattern_pixmap.as_ref(),
                tiny_skia::SpreadMode::Repeat,
                tiny_skia::FilterQuality::Bicubic,
                stroke.opacity().get(),
                patt_ts,
            )
        }
    }
    paint.anti_alias = path.rendering_mode().use_shape_antialiasing();
    paint.blend_mode = blend_mode;

    pixmap.stroke_path(path.data(), &paint, &stroke.to_tiny_skia(), transform, None);
    Some(())
}

fn convert_linear_gradient(
    gradient: &usvgr::LinearGradient,
    opacity: usvgr::Opacity,
) -> Option<tiny_skia::Shader<'_>> {
    let (mode, points) = convert_base_gradient(gradient, opacity)?;

    let shader = tiny_skia::LinearGradient::new(
        (gradient.x1(), gradient.y1()).into(),
        (gradient.x2(), gradient.y2()).into(),
        points,
        mode,
        gradient.transform(),
    )?;

    Some(shader)
}

fn convert_radial_gradient(
    gradient: &usvgr::RadialGradient,
    opacity: usvgr::Opacity,
) -> Option<tiny_skia::Shader<'_>> {
    let (mode, points) = convert_base_gradient(gradient, opacity)?;

    let shader = tiny_skia::RadialGradient::new(
        (gradient.fx(), gradient.fy()).into(),
        gradient.fr().get(),
        (gradient.cx(), gradient.cy()).into(),
        gradient.r().get(),
        points,
        mode,
        gradient.transform(),
    )?;

    Some(shader)
}

fn convert_base_gradient(
    gradient: &usvgr::BaseGradient,
    opacity: usvgr::Opacity,
) -> Option<(tiny_skia::SpreadMode, Vec<tiny_skia::GradientStop>)> {
    let mode = match gradient.spread_method() {
        usvgr::SpreadMethod::Pad => tiny_skia::SpreadMode::Pad,
        usvgr::SpreadMethod::Reflect => tiny_skia::SpreadMode::Reflect,
        usvgr::SpreadMethod::Repeat => tiny_skia::SpreadMode::Repeat,
    };

    let mut points = Vec::with_capacity(gradient.stops().len());
    for stop in gradient.stops() {
        let alpha = stop.opacity() * opacity;
        let color = tiny_skia::Color::from_rgba8(
            stop.color().red,
            stop.color().green,
            stop.color().blue,
            alpha.to_u8(),
        );
        points.push(tiny_skia::GradientStop::new(stop.offset().get(), color))
    }

    Some((mode, points))
}

fn render_pattern_pixmap<'a>(
    pattern: &usvgr::Pattern,
    ctx: &Context,
    transform: tiny_skia::Transform,
    cache: &'a mut crate::cache::SvgrCache,
    pixmap_pool: &'a crate::cache::PixmapPool,
) -> Option<(&'a tiny_skia::Pixmap, tiny_skia::Transform)> {
    let (sx, sy) = {
        let ts2 = transform.pre_concat(pattern.transform());
        ts2.get_scale()
    };

    let rect = pattern.rect();
    let img_size = tiny_skia::IntSize::from_wh(
        (rect.width() * sx).round() as u32,
        (rect.height() * sy).round() as u32,
    )?;

    let pixmap = cache.with_subpixmap_cache(
        pattern,
        transform,
        pixmap_pool,
        img_size,
        |mut pixmap, cache| {
            let mut transform = tiny_skia::Transform::from_scale(sx, sy);
            if let Some(vbox) = pattern.view_box() {
                let ts = vbox.to_transform(rect.size());
                transform = transform.pre_concat(ts);
            }

            crate::render::render_nodes(
                pattern.root(),
                ctx,
                transform,
                &mut pixmap.as_mut(),
                cache,
                pixmap_pool,
            );

            Some(pixmap)
        },
    )?;

    let mut ts = tiny_skia::Transform::default();
    ts = ts.pre_concat(pattern.transform());
    ts = ts.pre_translate(rect.x(), rect.y());
    ts = ts.pre_scale(1.0 / sx, 1.0 / sy);

    Some((pixmap, ts))
}

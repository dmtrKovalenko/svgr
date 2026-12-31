//! A shadow needs one blurred alpha plane. For a self-contained shadow,
//! avoid the full-size RGBA intermediates and composite into the source.

use rgb::{FromSlice, RGBA8};
use tiny_skia::{Pixmap, Transform};
use usvgr::filter::{ColorInterpolation, CompositeOperator, Filter, Input, Kind};

use super::{
    box_blur, convert_premultiplied, resolve_std_dev, scale_coordinates, TO_LINEAR, TO_SRGB,
};
use crate::blit::div255;

#[cfg(target_arch = "x86_64")]
mod avx2;

type Palette = [RGBA8; 256];

pub(super) fn drop_colors(fe: &usvgr::filter::DropShadow, cs: ColorInterpolation) -> Palette {
    let color = tiny_skia::Color::from_rgba8(
        fe.color().red,
        fe.color().green,
        fe.color().blue,
        fe.opacity().to_u8(),
    );
    let mut colors = std::array::from_fn(|a| {
        let mut color = color;
        color.apply_opacity(a as f32 / 255.0);
        let p = color.premultiply().to_color_u8();
        RGBA8::new(p.red(), p.green(), p.blue(), p.alpha())
    });
    match cs {
        ColorInterpolation::SRGB => convert_premultiplied(&mut colors, &TO_SRGB),
        ColorInterpolation::LinearRGB => convert_premultiplied(&mut colors, &TO_LINEAR),
    }
    colors
}

/// A flood is premultiplied and converted *before* feComposite applies
/// the alpha mask. This order rounds differently from feDropShadow.
fn flood_colors(fe: &usvgr::filter::Flood, cs: ColorInterpolation) -> Palette {
    let c = fe.color();
    let p = tiny_skia::Color::from_rgba8(c.red, c.green, c.blue, fe.opacity().to_u8())
        .premultiply()
        .to_color_u8();
    let mut pixel = [RGBA8::new(p.red(), p.green(), p.blue(), p.alpha())];
    if cs == ColorInterpolation::LinearRGB {
        convert_premultiplied(&mut pixel, &TO_LINEAR);
    }
    let p = pixel[0];
    std::array::from_fn(|a| {
        let scale = |v| div255(v as u32 * a as u32) as u8;
        RGBA8::new(scale(p.r), scale(p.g), scale(p.b), scale(p.a))
    })
}

/// Only fuse a complete filter with ordinary full-sized regions. Filters
/// with other inputs, other operations or reversed offsets use the general
/// evaluator. In particular the latter can pad a pixmap's negative edge.
pub(super) fn apply(filter: &Filter, ts: Transform, source: &mut Pixmap) -> Option<()> {
    let primitives = filter.primitives();
    let canvas = tiny_skia::IntRect::from_xywh(0, 0, source.width(), source.height())?;
    if !filter.rect().transform(ts)?.to_int_rect().contains(&canvas)
        || primitives.iter().any(|p| p.rect() != filter.rect())
    {
        return None;
    }
    let cs = primitives.last()?.color_interpolation();
    let (sx, sy, dx, dy, colors) = match primitives {
        [primitive] => {
            let Kind::DropShadow(fe) = primitive.kind() else {
                return None;
            };
            if *fe.input() != Input::SourceGraphic {
                return None;
            }
            (
                fe.std_dev_x().get(),
                fe.std_dev_y().get(),
                fe.dx(),
                fe.dy(),
                drop_colors(fe, cs),
            )
        }
        [b, o, middle @ .., m] => {
            let (Kind::GaussianBlur(blur), Kind::Offset(offset), Kind::Merge(merge)) =
                (b.kind(), o.kind(), m.kind())
            else {
                return None;
            };
            let refers = |i: &Input, name: &str| matches!(i, Input::Reference(s) if s == name);
            let last = middle.last()?;
            if *blur.input() != Input::SourceAlpha
                || !refers(offset.input(), b.result())
                || last.color_interpolation() != cs
                || !matches!(merge.inputs(), [i, Input::SourceGraphic] if refers(i, last.result()))
            {
                return None;
            }
            let colors = match middle {
                [f, c] => {
                    let (Kind::Flood(flood), Kind::Composite(composite)) = (f.kind(), c.kind())
                    else {
                        return None;
                    };
                    if !matches!(composite.operator(), CompositeOperator::In)
                        || !refers(composite.input1(), f.result())
                        || !refers(composite.input2(), o.result())
                        || f.result() == o.result()
                    {
                        return None;
                    }
                    flood_colors(flood, cs)
                }
                [p] => {
                    let Kind::ComponentTransfer(fe) = p.kind() else {
                        return None;
                    };
                    if !refers(fe.input(), o.result()) {
                        return None;
                    }
                    let mut colors = std::array::from_fn(|a| RGBA8::new(0, 0, 0, a as u8));
                    super::component_transfer::apply(
                        fe,
                        super::ImageRefMut::new(256, 1, &mut colors),
                    );
                    super::multiply_alpha(&mut colors);
                    colors
                }
                _ => return None,
            };
            (
                blur.std_dev_x().get(),
                blur.std_dev_y().get(),
                offset.dx(),
                offset.dy(),
                colors,
            )
        }
        _ => return None,
    };
    let (dx, dy) = scale_coordinates(dx, dy, ts)?;
    if dx < 0.0 || dy < 0.0 || dx >= source.width() as f32 || dy >= source.height() as f32 {
        return None;
    }
    let (sx, sy, true) = resolve_std_dev(sx, sy, ts)? else {
        return None;
    };
    let alpha = box_blur::blurred_alpha(source, sx, sy)?;
    let width = source.width() as usize;
    let (dx, dy) = (dx as usize, dy as usize);

    // The shadow by itself, already in the output color space. Most
    // pixels are either entirely foreground or entirely shadow.
    let linear = cs == ColorInterpolation::LinearRGB;
    let (to_linear, to_srgb) = (&*TO_LINEAR, &*TO_SRGB);
    let mut background = colors;
    if linear {
        convert_premultiplied(&mut background, to_srgb);
    }
    let opaque: [u8; 256] = std::array::from_fn(|c| to_srgb[255][to_linear[255][c] as usize]);
    let over = |s: &mut RGBA8, a: u8| {
        if s.a == 0 {
            *s = background[a as usize];
        } else if s.a == 255 {
            if linear {
                s.r = opaque[s.r as usize];
                s.g = opaque[s.g as usize];
                s.b = opaque[s.b as usize];
            }
        } else {
            let d = colors[a as usize];
            if linear {
                convert_premultiplied(std::slice::from_mut(s), to_linear);
            }
            let inv = 255 - u32::from(s.a);
            let channel = |src: u8, dst: u8| src.saturating_add(div255(u32::from(dst) * inv) as u8);
            *s = RGBA8::new(
                channel(s.r, d.r),
                channel(s.g, d.g),
                channel(s.b, d.b),
                channel(s.a, d.a),
            );
            if linear {
                convert_premultiplied(std::slice::from_mut(s), to_srgb);
            }
        }
    };

    let src = source.data_mut().as_rgba_mut();
    let (top, rows) = src.split_at_mut(width * dy);
    for p in top {
        over(p, 0);
    }
    #[cfg(target_arch = "x86_64")]
    let vectorized = std::is_x86_feature_detected!("avx2");
    for (row, mask) in rows.chunks_exact_mut(width).zip(alpha.chunks_exact(width)) {
        let (left, pixels) = row.split_at_mut(dx);
        for p in left {
            over(p, 0);
        }
        #[cfg(target_arch = "x86_64")]
        if vectorized {
            // SAFETY: AVX2 was detected above. The function uses checked
            // slices and hands mixed-alpha blocks and the tail back to over.
            unsafe { avx2::row(pixels, mask, &background, linear, &over) };
            continue;
        }
        for (p, a) in pixels.iter_mut().zip(mask) {
            over(p, *a);
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn vectorized_palette_matches_all_opaque_colors_and_mask_values() {
        if !std::is_x86_feature_detected!("avx2") {
            return;
        }
        let background: Palette = std::array::from_fn(|i| RGBA8::new(i as u8, 0, 0, 255));
        let over = |src: &mut RGBA8, mask: u8| {
            if src.a == 0 {
                *src = background[mask as usize];
            } else {
                convert_premultiplied(std::slice::from_mut(src), &TO_LINEAR);
                convert_premultiplied(std::slice::from_mut(src), &TO_SRGB);
            }
        };
        let mut src: Vec<_> = (0..=255)
            .map(|i| RGBA8::new(i, 255 - i, i ^ 23, 255))
            .collect();
        src.resize(521, RGBA8::default());
        src[514] = RGBA8::new(22, 40, 91, 135);
        let mask: Vec<_> = (0..src.len()).map(|i| i as u8).collect();
        let mut reference = src.clone();
        for (pixel, &a) in reference.iter_mut().zip(&mask) {
            over(pixel, a);
        }
        // SAFETY: checked above.
        unsafe { avx2::row(&mut src, &mask, &background, true, &over) };
        assert_eq!(src, reference);
    }

    #[test]
    fn fused_shadow_matches_generic_filter_graph() {
        for prims in [
            r##"<feDropShadow stdDeviation="4 7" dx="3.6" dy="2" flood-color="#FF9036" flood-opacity=".35"/>"##,
            r#"<feGaussianBlur in="SourceAlpha" stdDeviation="5"/>
                <feOffset dx="2" dy="3"/>
                <feComponentTransfer><feFuncA type="linear" slope="0.3"/></feComponentTransfer>
                <feMerge><feMergeNode/><feMergeNode in="SourceGraphic"/></feMerge>"#,
            r##"<feGaussianBlur in="SourceAlpha" stdDeviation="3"/>
                <feOffset dx="0" dy="2" result="blur"/>
                <feFlood flood-color="#a85030" flood-opacity=".6"/>
                <feComposite operator="in" in2="blur"/>
                <feMerge><feMergeNode/><feMergeNode in="SourceGraphic"/></feMerge>"##,
        ] {
            for space in ["linearRGB", "sRGB"] {
                let svg = format!(
                    r#"<svg width="64" height="32" xmlns="http://www.w3.org/2000/svg">
                    <filter id="f" x="0" y="0" width="100%" height="100%" color-interpolation-filters="{space}">{prims}</filter>
                    <rect width="64" height="32" filter="url(#f)"/>
                </svg>"#
                );
                let tree = usvgr::Tree::from_str(
                    &svg,
                    &usvgr::Options::default(),
                    #[cfg(feature = "text")]
                    &usvgr::fontdb::Database::new(),
                )
                .unwrap();
                let filter = &tree.filters()[0];
                let mut src = Pixmap::new(64, 32).unwrap();
                for (i, p) in src.data_mut().as_rgba_mut().iter_mut().enumerate() {
                    let a = match i % 3 {
                        0 => 0,
                        1 => 255,
                        _ => i as u8,
                    };
                    *p = RGBA8::new((i as u8).min(a), a / 3, a, a);
                }
                let mut expected = src.clone();
                let result = super::super::apply_inner(
                    filter,
                    Transform::identity(),
                    &mut expected,
                    &mut crate::SvgrCache::none(),
                    &crate::PixmapPool::new(),
                )
                .unwrap();
                super::super::apply_to_canvas(result, &mut expected).unwrap();
                super::apply(filter, Transform::identity(), &mut src).unwrap();
                for (a, b) in src.pixels().iter().zip(expected.pixels()) {
                    assert_eq!(a, b, "{space} {prims}");
                }
            }
        }
    }
}

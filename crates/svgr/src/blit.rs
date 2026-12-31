//! Integer offset pixmap compositing.
//!
//! Layers, cached groups and filter results are drawn back onto the canvas at whole pixel
//! positions. tiny-skia runs that through its floating point pipeline (its nearest-neighbour
//! `gather` stage only exists there), which made compositing a full-frame layer one of the
//! most expensive parts of a frame. Source-over at an integer offset is done here on 8-bit
//! premultiplied pixels instead; everything else still goes through tiny-skia.

use tiny_skia::{BlendMode, Mask, PixmapMut, PixmapPaint, PixmapRef, Transform};

#[cfg(target_arch = "x86_64")]
mod avx2;

pub(crate) trait FastDrawPixmap {
    /// Same as `draw_pixmap`, faster for source-over without a transform or a mask.
    fn fast_draw_pixmap(
        &mut self,
        x: i32,
        y: i32,
        src: PixmapRef,
        paint: &PixmapPaint,
        transform: Transform,
        mask: Option<&Mask>,
    );
}

impl FastDrawPixmap for PixmapMut<'_> {
    fn fast_draw_pixmap(
        &mut self,
        x: i32,
        y: i32,
        src: PixmapRef,
        paint: &PixmapPaint,
        transform: Transform,
        mask: Option<&Mask>,
    ) {
        // tiny-skia repeats the edge of a pixmap drawn at a negative offset, keep that
        if !transform.is_identity() || mask.is_some() || x < 0 || y < 0 {
            self.draw_pixmap(x, y, src, paint, transform, mask);
            return;
        }

        // The operators of `feComposite` and the common modes of `feBlend`. Every formula
        // comes twice: for channels in 0..=1 and times 255 for channels in 0..=255.
        let opacity = paint.opacity;
        let exact = has_exact_coordinates(self);
        match paint.blend_mode {
            // Vectorized for aarch64 only
            BlendMode::SourceOver if cfg!(target_arch = "aarch64") && opacity == 1.0 => {
                for_each_row(self, x, y, src, source_over_row)
            }
            BlendMode::SourceOver => source_over(self, x, y, src, opacity),
            _ if !exact => self.draw_pixmap(x, y, src, paint, transform, mask),
            BlendMode::SourceIn => blend(
                self,
                x,
                y,
                src,
                opacity,
                |s, _, _, da| s * da,
                |s, _, _, da| s * da,
            ),
            BlendMode::SourceOut => blend(
                self,
                x,
                y,
                src,
                opacity,
                |s, _, _, da| s * (1.0 - da),
                |s, _, _, da| s * (255 - da),
            ),
            BlendMode::SourceAtop => blend(
                self,
                x,
                y,
                src,
                opacity,
                |s, d, sa, da| s * da + d * (1.0 - sa),
                |s, d, sa, da| s * da + d * (255 - sa),
            ),
            BlendMode::Xor => blend(
                self,
                x,
                y,
                src,
                opacity,
                |s, d, sa, da| s * (1.0 - da) + d * (1.0 - sa),
                |s, d, sa, da| s * (255 - da) + d * (255 - sa),
            ),
            BlendMode::Multiply => blend(
                self,
                x,
                y,
                src,
                opacity,
                |s, d, sa, da| s * (1.0 - da) + d * (1.0 - sa) + s * d,
                |s, d, sa, da| s * (255 - da) + d * (255 - sa) + s * d,
            ),
            BlendMode::Screen => blend(
                self,
                x,
                y,
                src,
                opacity,
                |s, d, _, _| s + d - s * d,
                |s, d, _, _| (s + d) * 255 - s * d,
            ),
            _ => self.draw_pixmap(x, y, src, paint, transform, mask),
        }
    }
}

impl FastDrawPixmap for tiny_skia::Pixmap {
    fn fast_draw_pixmap(
        &mut self,
        x: i32,
        y: i32,
        src: PixmapRef,
        paint: &PixmapPaint,
        transform: Transform,
        mask: Option<&Mask>,
    ) {
        self.as_mut()
            .fast_draw_pixmap(x, y, src, paint, transform, mask);
    }
}

/// `v / 255` rounded to the nearest integer, exact for `v <= 255 * 255`.
#[inline(always)]
pub(crate) fn div255(v: u32) -> u32 {
    let v = v + 128;
    (v + (v >> 8)) >> 8
}

/// `u8 as f32 * (1.0 / 255.0)` like tiny-skia loads a channel.
static UNIT: [f32; 256] = {
    let mut table = [0.0; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = i as f32 * (1.0 / 255.0);
        i += 1;
    }
    table
};

/// Stores a channel like tiny-skia: clamped to 0..1, scaled and rounded half to even.
#[inline(always)]
fn unit_to_u8(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round_ties_even() as u8
}

/// Source-over with exactly the arithmetic of tiny-skia's floating point pipeline, so the
/// result is identical to `draw_pixmap`, just without its per-pixel stage machinery.
fn source_over(dst: &mut PixmapMut, x: i32, y: i32, src: PixmapRef, opacity: f32) {
    let opacity = opacity.clamp(0.0, 1.0);
    if opacity == 0.0 {
        return;
    }

    let (dst_width, dst_height) = (dst.width() as i32, dst.height() as i32);
    let (src_width, src_height) = (src.width() as i32, src.height() as i32);
    let left = x.max(0);
    let top = y.max(0);
    let right = x.saturating_add(src_width).min(dst_width);
    let bottom = y.saturating_add(src_height).min(dst_height);
    if left >= right || top >= bottom {
        return;
    }

    let row_len = ((right - left) * 4) as usize;
    let src_data = src.data();
    let dst_data = dst.data_mut();

    #[cfg(target_arch = "x86_64")]
    let use_avx2 = row_len >= 32 && std::is_x86_feature_detected!("avx2");

    for row in top..bottom {
        // Offsets into a large pixmap do not fit i32.
        let src_start = ((row - y) as usize * src_width as usize + (left - x) as usize) * 4;
        let dst_start = (row as usize * dst_width as usize + left as usize) * 4;
        let src_row = &src_data[src_start..src_start + row_len];
        let dst_row = &mut dst_data[dst_start..dst_start + row_len];

        #[cfg(target_arch = "x86_64")]
        if use_avx2 {
            // SAFETY: AVX2 was checked once before entering the row loop.
            unsafe { avx2::row(dst_row, src_row, opacity) };
            continue;
        }
        blend_row(dst_row, src_row, opacity);
    }
}

fn blend_row(dst_row: &mut [u8], src_row: &[u8], opacity: f32) {
    for (s, d) in src_row
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst_row.as_chunks_mut::<4>().0)
    {
        // a transparent source leaves the destination as is, an opaque one replaces it
        // (both exact in the floating point pipeline, see the tests)
        if s[3] == 0 {
            continue;
        }
        if s[3] == 255 && opacity == 1.0 {
            *d = *s;
            continue;
        }

        let mut source = [
            UNIT[s[0] as usize],
            UNIT[s[1] as usize],
            UNIT[s[2] as usize],
            UNIT[s[3] as usize],
        ];
        if opacity != 1.0 {
            for channel in &mut source {
                *channel *= opacity;
            }
        }

        let inv_alpha = 1.0 - source[3];
        for channel in 0..4 {
            d[channel] = unit_to_u8(UNIT[d[channel] as usize] * inv_alpha + source[channel]);
        }
    }
}

/// Source-over of a row at full opacity in integers: `s + d * (255 - sa) / 255` rounded
/// to the nearest. The same values as the floating point pipeline: the exact result is a
/// multiple of 1/255, never half way between two integers, where its rounding errors
/// could matter.
#[inline]
fn source_over_row(src: &[u8], dst: &mut [u8]) {
    #[cfg(target_arch = "aarch64")]
    let (src, dst) = source_over_neon(src, dst);

    for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
        match s[3] {
            // A transparent pixel can have a color: the filter of an image undershoots
            // alpha more than the color. It is not added.
            0 => {}
            255 => d.copy_from_slice(s),
            alpha => {
                let inv = 255 - alpha as u32;
                for channel in 0..4 {
                    let blended = s[channel] as u32 + div255(d[channel] as u32 * inv);
                    d[channel] = blended.min(255) as u8;
                }
            }
        }
    }
}

/// `source_over_row` for blocks of 16 pixels, returns what is left of the row.
#[cfg(target_arch = "aarch64")]
#[inline]
fn source_over_neon<'s, 'd>(src: &'s [u8], dst: &'d mut [u8]) -> (&'s [u8], &'d mut [u8]) {
    use std::arch::aarch64::*;

    const BLOCK: usize = 16 * 4;
    let mut src = src.chunks_exact(BLOCK);
    let mut dst = dst.chunks_exact_mut(BLOCK);
    // `zip` would drop a block of `src` when `dst` ends first
    debug_assert_eq!(src.len(), dst.len());
    for (s, d) in (&mut src).zip(&mut dst) {
        // SAFETY: NEON is part of every aarch64 target of std, both blocks are 64 bytes.
        unsafe {
            let source = vld4q_u8(s.as_ptr());
            let alpha = source.3;
            if vmaxvq_u8(alpha) == 0 {
                continue;
            }
            if vminvq_u8(alpha) == 255 {
                d.copy_from_slice(s);
                continue;
            }

            let inv = vmvnq_u8(alpha);
            // Zero for transparent pixels, their color is not added
            let visible = vtstq_u8(alpha, alpha);
            let blend = |s: uint8x16_t, d: uint8x16_t| {
                // `(v + ((v + 128) >> 8) + 128) >> 8`, `div255` in 16 bit
                let low = vmull_u8(vget_low_u8(d), vget_low_u8(inv));
                let high = vmull_high_u8(d, inv);
                let low = vraddhn_u16(low, vrshrq_n_u16::<8>(low));
                let kept = vraddhn_high_u16(low, high, vrshrq_n_u16::<8>(high));
                vqaddq_u8(vandq_u8(s, visible), kept)
            };
            let canvas = vld4q_u8(d.as_ptr());
            let result = uint8x16x4_t(
                blend(source.0, canvas.0),
                blend(source.1, canvas.1),
                blend(source.2, canvas.2),
                blend(source.3, canvas.3),
            );
            vst4q_u8(d.as_mut_ptr(), result);
        }
    }
    (src.remainder(), dst.into_remainder())
}

/// Calls `f` with every row of `src` at (`x`, `y`) and the row of `dst` under it, cut to the
/// pixels they share.
#[inline(always)]
fn for_each_row(
    dst: &mut PixmapMut,
    x: i32,
    y: i32,
    src: PixmapRef,
    mut f: impl FnMut(&[u8], &mut [u8]),
) {
    // The pixels before the first shared one in `src` and `dst`, and how many are shared.
    let overlap = |offset: i32, src_len: u32, dst_len: u32| {
        let src_start = (offset as i64).min(0).unsigned_abs() as usize;
        let dst_start = offset.max(0) as usize;
        let len = (src_len as usize)
            .saturating_sub(src_start)
            .min((dst_len as usize).saturating_sub(dst_start));
        (src_start, dst_start, len)
    };
    let (src_x, dst_x, width) = overlap(x, src.width(), dst.width());
    let (src_y, dst_y, height) = overlap(y, src.height(), dst.height());
    if width == 0 || height == 0 {
        return;
    }

    let (src_stride, dst_stride) = (src.width() as usize * 4, dst.width() as usize * 4);
    let src_rows = src.data().chunks_exact(src_stride).skip(src_y);
    let dst_rows = dst.data_mut().chunks_exact_mut(dst_stride).skip(dst_y);
    for (src, dst) in src_rows.zip(dst_rows).take(height) {
        f(
            &src[src_x * 4..][..width * 4],
            &mut dst[dst_x * 4..][..width * 4],
        );
    }
}

/// Blends `src` at (`x`, `y`) into `dst` with `f(source, destination, source alpha,
/// destination alpha)` for every channel, alpha included. The arithmetic of tiny-skia's
/// floating point pipeline for the blend modes that are one such formula.
///
/// At full opacity `f_255`, the formula times 255 in integers, is divided by 255 and
/// rounded instead. That is the same value: the exact result is a multiple of 1/255 and
/// never half way between two integers, where the rounding errors of `f` could matter.
#[inline(always)]
fn blend(
    dst: &mut PixmapMut,
    x: i32,
    y: i32,
    src: PixmapRef,
    opacity: f32,
    f: impl Fn(f32, f32, f32, f32) -> f32,
    f_255: impl Fn(u32, u32, u32, u32) -> u32,
) {
    let opacity = opacity.clamp(0.0, 1.0);
    for_each_row(dst, x, y, src, |src_row, dst_row| {
        if opacity == 1.0 {
            for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                let (sa, da) = (s[3] as u32, d[3] as u32);
                for channel in 0..4 {
                    let value = f_255(s[channel] as u32, d[channel] as u32, sa, da);
                    d[channel] = ((value + 127) / 255).min(255) as u8;
                }
            }
            return;
        }

        for (s, d) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
            let mut source = [
                UNIT[s[0] as usize],
                UNIT[s[1] as usize],
                UNIT[s[2] as usize],
                UNIT[s[3] as usize],
            ];
            if opacity != 1.0 {
                for channel in &mut source {
                    *channel *= opacity;
                }
            }
            let destination = [
                UNIT[d[0] as usize],
                UNIT[d[1] as usize],
                UNIT[d[2] as usize],
                UNIT[d[3] as usize],
            ];

            for channel in 0..4 {
                d[channel] = unit_to_u8(f(
                    source[channel],
                    destination[channel],
                    source[3],
                    destination[3],
                ));
            }
        }
    });
}

/// tiny-skia draws larger canvases in tiles, whose own coordinates round differently.
fn has_exact_coordinates(canvas: &PixmapMut) -> bool {
    const MAX_TILE: u32 = 8191;
    canvas.width() <= MAX_TILE && canvas.height() <= MAX_TILE
}

/// Whether the path is one rectangle with horizontal and vertical edges.
fn is_axis_aligned_rect(path: &tiny_skia::Path) -> bool {
    use tiny_skia::PathSegment;

    let mut corners = [tiny_skia::Point::zero(); 5];
    let mut len = 0;
    for segment in path.segments() {
        match segment {
            PathSegment::MoveTo(p) if len == 0 => corners[0] = p,
            PathSegment::LineTo(p) if len < 5 => corners[len] = p,
            PathSegment::Close if len >= 4 => continue,
            _ => return false,
        }
        len += 1;
    }
    let [a, b, c, d, end] = corners;
    if len < 4 || (len == 5 && end != a) {
        return false;
    }
    (a.x == b.x && b.y == c.y && c.x == d.x && d.y == a.y)
        || (a.y == b.y && b.x == c.x && c.y == d.y && d.x == a.x)
}

/// Fills the rectangle `path` with `tile` repeated in both directions, source-over. `inverse` maps
/// canvas pixels to tile pixels and only moves them: every canvas pixel is one tile pixel,
/// read like tiny-skia's pattern reads it. The result is the same as `fill_path` with that
/// pattern, without its pipeline that gathers and blends every pixel in floating point.
///
/// `None` when this would not be faster, nothing is drawn then. Only a rectangle covers all
/// of its bounds: for other shapes it takes longer to find the covered pixels.
pub(crate) fn fill_tiled(
    dst: &mut PixmapMut,
    tile: PixmapRef,
    inverse: Transform,
    path: &tiny_skia::Path,
    rule: tiny_skia::FillRule,
    anti_alias: bool,
    transform: Transform,
) -> Option<()> {
    // Far away tiles are not found with the same arithmetic
    const MAX_OFFSET: f32 = 1e6;
    if !has_exact_coordinates(dst) || inverse.tx.abs().max(inverse.ty.abs()) > MAX_OFFSET {
        return None;
    }

    if transform.has_skew() || !is_axis_aligned_rect(path) {
        return None;
    }
    let path = path.clone().transform(transform)?;
    let bounds = path.bounds();
    let range = |from: f32, to: f32, len: u32| {
        let from = (from.floor().max(0.0) as u32).min(len) as usize;
        let to = (to.ceil().max(0.0) as u32).min(len) as usize;
        (from < to).then_some(from..to)
    };
    let columns = range(bounds.left(), bounds.right(), dst.width())?;
    let rows = range(bounds.top(), bounds.bottom(), dst.height())?;

    // The coverage has the size of the canvas and the whole tile is checked, both have to
    // pay off.
    let area = columns.len() * rows.len();
    if area < dst.width() as usize * dst.height() as usize / 8
        || area < tile.width() as usize * tile.height() as usize
    {
        return None;
    }
    // tiny-skia adds the color of transparent pixels, the filter of an image makes some.
    let invalid = |p: &[u8]| p[3] == 0 && p[..3] != [0; 3];
    if tile.data().chunks_exact(4).any(invalid) {
        return None;
    }

    let mut mask = Mask::new(dst.width(), dst.height())?;
    mask.fill_path(&path, rule, anti_alias, Transform::identity());

    // The arithmetic of the `repeat` and `gather` stages.
    let tile_index = |canvas: usize, translate: f32, len: u32| -> usize {
        let len = len as f32;
        let position = (canvas as f32 + 0.5) + translate;
        let position = position - (position * (1.0 / len)).floor() * len;
        let last = f32::from_bits(len.to_bits() - 1);
        position.max(0.0).min(last) as usize
    };
    let tile_columns: Vec<usize> = columns
        .clone()
        .map(|x| tile_index(x, inverse.tx, tile.width()) * 4)
        .collect();

    let tile_stride = tile.width() as usize * 4;
    let width = dst.width() as usize;
    let dst_data = dst.data_mut();
    // A row of the tile as it is repeated on the canvas
    let mut source = vec![0u8; columns.len() * 4];
    let mut source_row = None;

    for y in rows {
        let tile_y = tile_index(y, inverse.ty, tile.height());
        if source_row != Some(tile_y) {
            source_row = Some(tile_y);
            let tile_row = &tile.data()[tile_y * tile_stride..][..tile_stride];
            for (s, x) in source.chunks_exact_mut(4).zip(&tile_columns) {
                s.copy_from_slice(&tile_row[*x..*x + 4]);
            }
        }

        let coverage = &mask.data()[y * width..][columns.clone()];
        let dst_row = &mut dst_data[(y * width + columns.start) * 4..][..source.len()];
        // Runs that are covered completely are blended in integers.
        let mut x = 0;
        while x < coverage.len() {
            let start = x;
            match coverage[x] {
                255 => {
                    x += coverage[x..].iter().take_while(|c| **c == 255).count();
                    let run = start * 4..x * 4;
                    source_over_row(&source[run.clone()], &mut dst_row[run]);
                }
                0 => x += coverage[x..].iter().take_while(|c| **c == 0).count(),
                c => {
                    x += 1;
                    let c = c as f32 * (1.0 / 255.0);
                    let s = &source[start * 4..x * 4];
                    let d = &mut dst_row[start * 4..x * 4];
                    let inv_alpha = 1.0 - UNIT[s[3] as usize] * c;
                    for channel in 0..4 {
                        let s = UNIT[s[channel] as usize] * c;
                        d[channel] = unit_to_u8(UNIT[d[channel] as usize] * inv_alpha + s);
                    }
                }
            }
        }
    }

    Some(())
}

/// Source-over of `src` placed at the fractional position (`x`, `y`) with bilinear
/// filtering. The offset is the same for every pixel, so are the four filter weights.
pub(crate) fn source_over_translated(
    dst: &mut PixmapMut,
    x: f32,
    y: f32,
    src: PixmapRef,
    opacity: f32,
) {
    translate::<true>(dst, x, y, src, opacity);
}

fn translate<const VECTORIZE: bool>(
    dst: &mut PixmapMut,
    x: f32,
    y: f32,
    src: PixmapRef,
    opacity: f32,
) {
    let (left, top) = (x.floor(), y.floor());
    let (fx, fy) = (x - left, y - top);
    if fx == 0.0 && fy == 0.0 && left >= 0.0 && top >= 0.0 {
        source_over(dst, left as i32, top as i32, src, opacity);
        return;
    }

    let opacity = (opacity.clamp(0.0, 1.0) * 255.0 + 0.5) as u32;
    if opacity == 0 {
        return;
    }

    // 8 bit weights of the source pixel to the left/top and to the right/bottom
    let wx = (fx * 256.0 + 0.5) as u32;
    let wy = (fy * 256.0 + 0.5) as u32;
    let weights = [
        (256 - wx) * (256 - wy),
        wx * (256 - wy),
        (256 - wx) * wy,
        wx * wy,
    ];

    let (left, top) = (left as i32, top as i32);
    let (src_width, src_height) = (src.width() as i32, src.height() as i32);
    let (dst_width, dst_height) = (dst.width() as i32, dst.height() as i32);
    let src_data = src.data();
    let dst_data = dst.data_mut();

    // transparent outside of the source
    let pixel = |sx: i32, sy: i32| -> [u32; 4] {
        if sx < 0 || sy < 0 || sx >= src_width || sy >= src_height {
            return [0; 4];
        }
        let index = (sy as usize * src_width as usize + sx as usize) * 4;
        [
            src_data[index] as u32,
            src_data[index + 1] as u32,
            src_data[index + 2] as u32,
            src_data[index + 3] as u32,
        ]
    };

    // With a fractional offset the source covers one more row and column.
    let first = left.max(0);
    let last = left
        .saturating_add(src_width)
        .saturating_add(1)
        .min(dst_width);
    if first >= last {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    let use_avx2 = VECTORIZE && std::is_x86_feature_detected!("avx2");
    for row in top.max(0)
        ..top
            .saturating_add(src_height)
            .saturating_add(1)
            .min(dst_height)
    {
        let sy = row - top;
        #[cfg(target_arch = "x86_64")]
        let (start, end) = if use_avx2 && sy > 0 && sy < src_height {
            let start = (left + 1).max(first);
            let count = (left.saturating_add(src_width).min(last) - start).max(0) / 8 * 8;
            if count != 0 {
                let src_stride = src_width as usize * 4;
                let index = sy as usize * src_stride + (start - left - 1) as usize * 4;
                let dst = (row as usize * dst_width as usize + start as usize) * 4;
                let len = count as usize * 4;
                // SAFETY: AVX2 was detected. Only interior columns and rows
                // have the four samples needed by the vectorized blit.
                unsafe {
                    avx2::translated_row(
                        &mut dst_data[dst..dst + len],
                        &src_data[index..index + len + 4],
                        &src_data[index - src_stride..index - src_stride + len + 4],
                        wx,
                        wy,
                        opacity,
                    );
                }
            }
            (start, start + count)
        } else {
            (first, first)
        };
        #[cfg(not(target_arch = "x86_64"))]
        let (start, end) = (first, first);
        for column in (first..start).chain(end..last) {
            let sx = column - left;
            // the destination pixel mixes the source pixels at (sx - 1, sy - 1) .. (sx, sy)
            let samples = [
                pixel(sx, sy),
                pixel(sx - 1, sy),
                pixel(sx, sy - 1),
                pixel(sx - 1, sy - 1),
            ];

            let mut color = [0u32; 4];
            for (sample, weight) in samples.iter().zip(weights) {
                for channel in 0..4 {
                    color[channel] += sample[channel] * weight;
                }
            }
            // 16 bit weights sum to 65536
            let mut color = color.map(|c| (c + 32768) >> 16);
            if opacity != 255 {
                color = color.map(|c| div255(c * opacity));
            }

            let a = color[3];
            if a == 0 {
                continue;
            }
            let index = (row as usize * dst_width as usize + column as usize) * 4;
            let d = &mut dst_data[index..index + 4];
            let inv = 255 - a;
            for channel in 0..4 {
                d[channel] = (color[channel] + div255(d[channel] as u32 * inv)).min(255) as u8;
            }
        }
    }
}

/// Keeps of every pixel of `dst` what the alpha of `mask` covers, or what it does not
/// cover when `inverted`. The pixmaps have the same size.
///
/// The values of `Mask::from_pixmap` (and `invert`) with `apply_mask`, without the mask in
/// between and tiny-skia's pipeline: one pass over the pixels instead of three.
pub(crate) fn mask_with_alpha(dst: &mut tiny_skia::Pixmap, mask: PixmapRef, inverted: bool) {
    if dst.width() != mask.width() || dst.height() != mask.height() {
        log::warn!("Pixmap and Mask are expected to have the same size");
        return;
    }

    let flip = if inverted { 255 } else { 0 };
    for (d, m) in dst
        .data_mut()
        .chunks_exact_mut(4)
        .zip(mask.data().chunks_exact(4))
    {
        let coverage = (m[3] ^ flip) as u16;
        for channel in d {
            // the division by 255 of tiny-skia's integer pipeline
            *channel = ((*channel as u16 * coverage + 255) >> 8) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_store_round_trips() {
        for value in 0..=255u8 {
            assert_eq!(unit_to_u8(UNIT[value as usize]), value);
            assert_eq!(unit_to_u8(UNIT[value as usize] * 1.0 + 0.0), value);
        }
    }
    use tiny_skia::Pixmap;

    fn random_premultiplied(width: u32, height: u32, seed: &mut u32) -> Pixmap {
        let mut pixmap = Pixmap::new(width, height).unwrap();
        for pixel in pixmap.data_mut().chunks_exact_mut(4) {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 17;
            *seed ^= *seed << 5;
            let alpha = match *seed % 4 {
                0 => 0,
                1 => 255,
                _ => (*seed >> 8) as u8,
            };
            for (channel, value) in pixel[..3].iter_mut().enumerate() {
                *value = ((*seed >> (channel * 7)) as u8).min(alpha);
            }
            pixel[3] = alpha;
        }
        pixmap
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn vector_blits_match_scalar_at_all_opacities() {
        if !std::is_x86_feature_detected!("avx2") {
            return;
        }
        let mut seed = 0x9abe_deaf;
        for i in 0..=256 {
            let width = 8 + i % 49;
            let src = random_premultiplied(width, 9, &mut seed);
            let dst = random_premultiplied(width, 9, &mut seed);
            let opacity = i as f32 / 256.0;

            let mut reference = dst.clone();
            blend_row(reference.data_mut(), src.data(), opacity);
            let mut actual = dst.clone();
            // SAFETY: AVX2 was detected above.
            unsafe { avx2::row(actual.data_mut(), src.data(), opacity) };
            assert_eq!(actual.data(), reference.data(), "opacity {opacity}");

            // Cross both borders, all subpixel weights and all SIMD tail lengths.
            let x = (i % 7) as f32 - 3.0 + opacity;
            let y = (i % 5) as f32 - 2.0 + ((i * 137) % 257) as f32 / 256.0;
            let mut reference = dst.clone();
            translate::<false>(&mut reference.as_mut(), x, y, src.as_ref(), opacity);
            let mut actual = dst;
            source_over_translated(&mut actual.as_mut(), x, y, src.as_ref(), opacity);
            assert_eq!(
                actual.data(),
                reference.data(),
                "translated {x}, {y}, {opacity}"
            );
        }
    }

    #[test]
    fn matches_tiny_skia_exactly() {
        let mut seed = 0xDEAD_BEEF;
        for (x, y, opacity) in [
            (0, 0, 1.0),
            (7, 3, 1.0),
            (5, 9, 0.5),
            (30, 20, 0.33),
            (40, 40, 0.9),
            (60, 0, 1.0),
        ] {
            let src = random_premultiplied(37, 29, &mut seed);
            let dst = random_premultiplied(48, 40, &mut seed);
            let paint = PixmapPaint {
                opacity,
                ..Default::default()
            };

            let mut expected = dst.clone();
            expected.draw_pixmap(x, y, src.as_ref(), &paint, Transform::identity(), None);
            let mut actual = dst.clone();
            actual.fast_draw_pixmap(x, y, src.as_ref(), &paint, Transform::identity(), None);

            for (index, (e, a)) in expected.data().iter().zip(actual.data()).enumerate() {
                let pixel = index / 4;
                assert!(
                    e == a,
                    "{e} vs {a} at offset ({x}, {y}) opacity {opacity}, pixel ({}, {}) channel {}, dst {:?}",
                    pixel % 48,
                    pixel / 48,
                    index % 4,
                    &dst.data()[pixel * 4..pixel * 4 + 4],
                );
            }
        }
    }

    #[test]
    fn blend_modes_match_tiny_skia_exactly() {
        let mut seed = 0xFEED_F00D;
        for blend_mode in [
            BlendMode::SourceIn,
            BlendMode::SourceOut,
            BlendMode::SourceAtop,
            BlendMode::Xor,
            BlendMode::Multiply,
            BlendMode::Screen,
        ] {
            for (x, y, opacity) in [(0, 0, 1.0), (7, 3, 1.0), (5, 9, 0.5), (30, 20, 0.33)] {
                let src = random_premultiplied(37, 29, &mut seed);
                let dst = random_premultiplied(48, 40, &mut seed);
                let paint = PixmapPaint {
                    opacity,
                    blend_mode,
                    ..Default::default()
                };

                let mut expected = dst.clone();
                expected.draw_pixmap(x, y, src.as_ref(), &paint, Transform::identity(), None);
                let mut actual = dst.clone();
                actual.fast_draw_pixmap(x, y, src.as_ref(), &paint, Transform::identity(), None);

                assert!(
                    expected.data() == actual.data(),
                    "{blend_mode:?} at offset ({x}, {y}) opacity {opacity}"
                );
            }
        }
    }

    #[test]
    fn integer_source_over_matches_the_floating_point_one() {
        // Every source channel, source alpha and destination channel. The transparent
        // pixel at the end of each block keeps the shortcuts from hiding the blending.
        let destination: Vec<u8> = (0..=255u8)
            .flat_map(|d| [d, d, d, d, 255 - d, d, d / 2, d])
            .collect();
        for sa in 0..=255u8 {
            for s in 0..=255u8 {
                let mut src: Vec<u8> = [s, s, s, sa].repeat(destination.len() / 4);
                for pixel in src.chunks_exact_mut(4).skip(15).step_by(16) {
                    pixel.copy_from_slice(&[s, 0, s, 0]);
                }
                let mut actual = destination.clone();
                source_over_row(&src, &mut actual);

                for ((s, d), actual) in src
                    .chunks_exact(4)
                    .zip(destination.chunks_exact(4))
                    .zip(actual.chunks_exact(4))
                {
                    let inv_alpha = 1.0 - UNIT[s[3] as usize];
                    for channel in 0..4 {
                        let (s_c, d_c) = (UNIT[s[channel] as usize], UNIT[d[channel] as usize]);
                        let expected = match s[3] {
                            0 => d[channel],
                            _ => unit_to_u8(d_c * inv_alpha + s_c),
                        };
                        assert_eq!(actual[channel], expected, "{s:?} over {d:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn tiled_fill_matches_tiny_skia_exactly() {
        let mut seed = 0x7157_ED00;
        let tile = random_premultiplied(13, 9, &mut seed);
        let mut builder = tiny_skia::PathBuilder::new();
        builder.push_rect(tiny_skia::Rect::from_xywh(2.25, 3.5, 60.4, 50.7).unwrap());
        let path = builder.finish().unwrap();

        for (pattern_ts, transform) in [
            (Transform::identity(), Transform::identity()),
            (Transform::from_translate(5.0, -3.0), Transform::identity()),
            (
                Transform::from_translate(0.25, 7.5),
                Transform::from_translate(11.0, 4.0),
            ),
            (
                Transform::from_scale(0.5, 0.5),
                Transform::from_scale(2.0, 2.0),
            ),
        ] {
            let dst = random_premultiplied(96, 80, &mut seed);

            let mut expected = dst.clone();
            let mut paint = tiny_skia::Paint::default();
            paint.shader = tiny_skia::Pattern::new(
                tile.as_ref(),
                tiny_skia::SpreadMode::Repeat,
                tiny_skia::FilterQuality::Bicubic,
                1.0,
                pattern_ts,
            );
            let rule = tiny_skia::FillRule::Winding;
            expected.fill_path(&path, &paint, rule, transform, None);

            let inverse = pattern_ts.post_concat(transform).invert().unwrap();
            assert!(inverse.is_identity() || inverse.is_translate());
            let mut actual = dst.clone();
            fill_tiled(
                &mut actual.as_mut(),
                tile.as_ref(),
                inverse,
                &path,
                rule,
                true,
                transform,
            )
            .unwrap();

            assert!(
                expected.data() == actual.data(),
                "{pattern_ts:?} {transform:?}"
            );
        }
    }

    #[test]
    fn only_rectangles_are_recognized() {
        use tiny_skia::{PathBuilder, Rect};
        let rect = Rect::from_xywh(3.0, 4.0, 50.0, 60.5).unwrap();
        let path = PathBuilder::from_rect(rect);
        assert!(is_axis_aligned_rect(&path));
        let scaled = Transform::from_row(-2.0, 0.0, 0.0, 1.5, 7.0, 0.3);
        assert!(is_axis_aligned_rect(
            &path.clone().transform(scaled).unwrap()
        ));
        let rotated = path.transform(Transform::from_rotate(3.0)).unwrap();
        assert!(!is_axis_aligned_rect(&rotated));

        let polygon = |points: &[(f32, f32)]| {
            let mut builder = PathBuilder::new();
            builder.move_to(points[0].0, points[0].1);
            for (x, y) in &points[1..] {
                builder.line_to(*x, *y);
            }
            builder.close();
            is_axis_aligned_rect(&builder.finish().unwrap())
        };
        assert!(polygon(&[(0.0, 0.0), (0.0, 9.0), (9.0, 9.0), (9.0, 0.0)]));
        assert!(!polygon(&[(0.0, 0.0), (9.0, 9.0), (9.0, 0.0), (0.0, 9.0)]));
        assert!(!polygon(&[(0.0, 0.0), (9.0, 0.0), (9.0, 9.0)]));

        let mut builder = PathBuilder::new();
        builder.push_rect(rect);
        builder.push_rect(rect);
        assert!(!is_axis_aligned_rect(&builder.finish().unwrap()));
        let mut builder = PathBuilder::new();
        builder.push_circle(9.0, 9.0, 9.0);
        assert!(!is_axis_aligned_rect(&builder.finish().unwrap()));
    }

    #[test]
    fn tiles_with_other_arithmetic_are_left_to_tiny_skia() {
        let fill = |width: u32, tile: [u8; 8], tx: f32| {
            let mut dst = Pixmap::new(width, 1).unwrap();
            let tile = PixmapRef::from_bytes(&tile, 2, 1).unwrap();
            let rect = tiny_skia::Rect::from_xywh(0.0, 0.0, width as f32, 1.0).unwrap();
            fill_tiled(
                &mut dst.as_mut(),
                tile,
                Transform::from_translate(tx, 0.0),
                &tiny_skia::PathBuilder::from_rect(rect),
                tiny_skia::FillRule::Winding,
                true,
                Transform::identity(),
            )
        };
        let valid = [255, 0, 0, 255, 0, 0, 255, 255];
        assert!(fill(8191, valid, 0.5).is_some());
        assert!(fill(8192, valid, 0.5).is_none());
        assert!(fill(4, valid, 8589934592.0).is_none());
        assert!(fill(4, [8, 0, 0, 0, 0, 0, 0, 255], 0.0).is_none());
    }

    #[test]
    fn translated_blit_matches_bilinear_reference() {
        let mut seed = 0xC0FF_EE11;
        let src = random_premultiplied(9, 7, &mut seed);
        for (x, y) in [(3.25f32, 2.5f32), (0.75, 0.0), (10.0, 4.5), (-2.5, 1.125)] {
            let dst = random_premultiplied(24, 16, &mut seed);
            let mut actual = dst.clone();
            source_over_translated(&mut actual.as_mut(), x, y, src.as_ref(), 1.0);

            for row in 0..16 {
                for column in 0..24 {
                    // bilinear sample of the source at the pixel center
                    let u = column as f32 + 0.5 - x - 0.5;
                    let v = row as f32 + 0.5 - y - 0.5;
                    let (u0, v0) = (u.floor(), v.floor());
                    let (fu, fv) = (u - u0, v - v0);
                    let get = |sx: f32, sy: f32, c: usize| -> f32 {
                        if sx < 0.0 || sy < 0.0 || sx >= 9.0 || sy >= 7.0 {
                            0.0
                        } else {
                            src.data()[((sy as usize) * 9 + sx as usize) * 4 + c] as f32
                        }
                    };
                    let sample = |c: usize| {
                        get(u0, v0, c) * (1.0 - fu) * (1.0 - fv)
                            + get(u0 + 1.0, v0, c) * fu * (1.0 - fv)
                            + get(u0, v0 + 1.0, c) * (1.0 - fu) * fv
                            + get(u0 + 1.0, v0 + 1.0, c) * fu * fv
                    };
                    let a = sample(3);
                    for c in 0..4 {
                        let d = dst.data()[(row * 24 + column) * 4 + c] as f32;
                        let expected = sample(c) + d * (1.0 - a / 255.0);
                        let got = actual.data()[(row * 24 + column) * 4 + c] as f32;
                        assert!(
                            (expected - got).abs() <= 2.0,
                            "{expected} vs {got} at ({column}, {row}) offset ({x}, {y})"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn mask_with_alpha_matches_tiny_skia_exactly() {
        let mut seed = 0x0BAD_CAFE;
        for inverted in [false, true] {
            // Wider than the batch of tiny-skia's pipeline and not a multiple of it.
            let dst = random_premultiplied(53, 19, &mut seed);
            let clip = random_premultiplied(53, 19, &mut seed);

            let mut expected = dst.clone();
            let mut mask = Mask::from_pixmap(clip.as_ref(), tiny_skia::MaskType::Alpha);
            if inverted {
                mask.invert();
            }
            expected.apply_mask(&mask);

            let mut actual = dst.clone();
            mask_with_alpha(&mut actual, clip.as_ref(), inverted);
            assert!(expected.data() == actual.data(), "inverted {inverted}");
        }
    }
}

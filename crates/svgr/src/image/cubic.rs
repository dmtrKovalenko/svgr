//! Axis-aligned bicubic image scaling. Use the same sample centers, edge
//! extension and Mitchell weights as tiny-skia, but filter one axis at a
//! time and keep the four horizontally filtered rows needed by the next row.

use tiny_skia::{IntRect, PixmapMut, PixmapRef, Transform};

#[cfg(target_arch = "x86_64")]
mod avx2;

type Pixel = [u8; 4];
type Color = [f32; 4];
const UNIT: f32 = 1.0 / 255.0;
// Recompute samples within 0.002 of a half-integer. See blend().
const CLOSE: f32 = 0.498;

struct Taps {
    first: u32,
    // Four consecutive taps in the interior. At an edge or across
    // an f32 precision boundary a tap can repeat or skip a pixel.
    offsets: [u8; 4],
    weight: [f32; 4],
}

impl Taps {
    fn indices(&self) -> [u32; 4] {
        self.offsets.map(|v| self.first + u32::from(v))
    }
    /// Bound the residual background contribution when all taps are opaque.
    #[cfg(target_arch = "x86_64")]
    fn unit_sum(&self) -> bool {
        (self.weight.map(f64::from).iter().sum::<f64>() - 1.0).abs() <= 5e-7
    }

    fn new(position: f32, limit: u32) -> Self {
        let near = |t: f32| t * (t * ((-21. / 18.) * t + 27. / 18.) + 9. / 18.) + 1. / 18.;
        let far = |t: f32| (t * t) * ((7. / 18.) * t - 6. / 18.);
        let t = position + 0.5;
        let t = t - t.floor();
        let mut tap = position - 1.5;
        let first = (tap as u32).min(limit - 1);
        Self {
            first,
            offsets: std::array::from_fn(|_| {
                let index = (tap as u32).min(limit - 1);
                tap += 1.0;
                debug_assert!(index - first <= 4);
                (index - first) as u8
            }),
            weight: [far(1.0 - t), near(1.0 - t), near(t), far(t)],
        }
    }
}

pub(super) fn draw(dst: &mut PixmapMut, src: PixmapRef, bounds: IntRect, inverse: Transform) {
    let src_width = src.width() as usize;
    let dst_width = dst.width() as usize;
    let src_data: &[Pixel] = bytemuck::cast_slice(src.data());
    let dst_data: &mut [Pixel] = bytemuck::cast_slice_mut(dst.data_mut());
    let xtaps: Vec<_> = (bounds.left()..bounds.right())
        .map(|x| Taps::new((x as f32 + 0.5) * inverse.sx + inverse.tx, src.width()))
        .collect();
    // Allow one spare slot: an f32 just below an integer can round up
    // when adding one across a power of two, skipping an input row.
    const SLOTS: usize = 5;
    let mut rows: [_; SLOTS] = std::array::from_fn(|_| vec![[0.0; 4]; xtaps.len()]);
    #[cfg(target_arch = "x86_64")]
    let unit_x = xtaps.iter().all(Taps::unit_sum);
    #[cfg(target_arch = "x86_64")]
    let mut opaque = [false; SLOTS];
    let mut ready = [None; SLOTS];
    #[cfg(target_arch = "x86_64")]
    let avx2 = std::is_x86_feature_detected!("avx2");
    for y in bounds.top()..bounds.bottom() {
        let ytaps = Taps::new((y as f32 + 0.5) * inverse.sy + inverse.ty, src.height());
        let indices = ytaps.indices();
        let inputs =
            indices.map(|sy| &src_data[sy as usize * src_width..(sy as usize + 1) * src_width]);
        for (&sy, input) in indices.iter().zip(inputs) {
            let slot = sy as usize % SLOTS;
            if ready[slot] != Some(sy) {
                #[cfg(target_arch = "x86_64")]
                if avx2 {
                    // SAFETY: AVX2 was detected above.
                    opaque[slot] = unsafe { avx2::horizontal(input, &xtaps, &mut rows[slot]) };
                } else {
                    horizontal(input, &xtaps, &mut rows[slot]);
                }
                #[cfg(not(target_arch = "x86_64"))]
                horizontal(input, &xtaps, &mut rows[slot]);
                ready[slot] = Some(sy);
            }
        }
        let start = y as usize * dst_width + bounds.left() as usize;
        let dst_row = &mut dst_data[start..start + xtaps.len()];
        let filtered = indices.map(|sy| rows[sy as usize % SLOTS].as_slice());
        #[cfg(target_arch = "x86_64")]
        let done = if avx2 {
            // SAFETY: AVX2 was detected above. The last odd pixel stays scalar.
            unsafe {
                if unit_x
                    && ytaps.unit_sum()
                    && indices.iter().all(|&sy| opaque[sy as usize % SLOTS])
                {
                    avx2::vertical::<true>(dst_row, filtered, &xtaps, &ytaps, &inputs)
                } else {
                    avx2::vertical::<false>(dst_row, filtered, &xtaps, &ytaps, &inputs)
                }
            }
        } else {
            0
        };
        #[cfg(not(target_arch = "x86_64"))]
        let done = 0;
        let [a, b, c, d] = filtered;
        let [wa, wb, wc, wd] = ytaps.weight;
        for (i, dst) in dst_row.iter_mut().enumerate().skip(done) {
            let color = std::array::from_fn(|ch| {
                a[i][ch] * wa + b[i][ch] * wb + c[i][ch] * wc + d[i][ch] * wd
            });
            let (pixel, close) = blend(color, *dst);
            *dst = if close {
                exact(&xtaps[i], &ytaps, &inputs, *dst)
            } else {
                pixel
            };
        }
    }
}

fn horizontal(src: &[Pixel], taps: &[Taps], dst: &mut [Color]) -> bool {
    let mut alpha = 255;
    for (taps, color) in taps.iter().zip(dst) {
        let [a, b, c, d] = taps.indices().map(|i| src[i as usize]);
        alpha &= a[3] & b[3] & c[3] & d[3];
        let [wa, wb, wc, wd] = taps.weight;
        *color = std::array::from_fn(|ch| {
            (a[ch] as f32 * wa + b[ch] as f32 * wb + c[ch] as f32 * wc + d[ch] as f32 * wd) * UNIT
        });
    }
    alpha == 255
}

// Changing the order of floating-point additions can change how an 8-bit
// channel rounds. The sum of the absolute weights is < 1.2 on each axis.
// With f32 unit roundoff u = 2^-24, the 16-tap sum and the two 4-tap
// sums have errors below 1.44 * 20u and 1.44 * 12u respectively (including
// products and normalization). Even after source-over combines the errors
// in color and alpha, the difference is smaller than 0.002 byte units.
// If every tap is opaque and both axes pass unit_sum(), the 16-tap
// alpha differs from 1 by at most 1.01e-6 + 1.44 * 20u. Omitting the
// backdrop thus contributes at most 0.0007 byte units. The filtered
// color contributes at most 1.44 * 32u * 255 < 0.00071 more.
// Near a half-integer, fall back to tiny-skia's exact order of operations.
#[inline(always)]
fn blend(color: Color, dst: Pixel) -> (Pixel, bool) {
    let inv = 1.0 - color[3].clamp(0.0, 1.0);
    let mut close = false;
    let pixel = std::array::from_fn(|ch| {
        let v = (dst[ch] as f32 * UNIT * inv + color[ch].clamp(0.0, 1.0)).min(1.0) * 255.0;
        // Above 2^23 the spacing of f32 is one. Adding 2^23 rounds v
        // to nearest even and leaves the integer in the mantissa.
        const BIAS: f32 = 8388608.0;
        let rounded = v + BIAS;
        close |= (v - (rounded - BIAS)).abs() >= CLOSE;
        rounded.to_bits() as u8
    });
    (pixel, close)
}

// A call takes the registers of the loops around it, even when it is rare.
#[inline(always)]
fn exact(x: &Taps, y: &Taps, rows: &[&[Pixel]; 4], dst: Pixel) -> Pixel {
    blend(sum(x, y, rows), dst).0
}

/// All 16 samples in the order of tiny-skia.
#[inline(always)]
fn sum(x: &Taps, y: &Taps, rows: &[&[Pixel]; 4]) -> Color {
    let mut color = [0.0; 4];
    for (row, wy) in rows.iter().zip(y.weight) {
        for (&col, wx) in x.indices().iter().zip(x.weight) {
            let weight = wx * wy;
            let pixel = row[col as usize];
            for ch in 0..4 {
                color[ch] += weight * (pixel[ch] as f32 * UNIT);
            }
        }
    }
    color
}

/// Draws the image under any invertible transform. `coverage` has a value for every
/// pixel of `bounds`, and `clip` one for every pixel of the canvas.
pub(super) fn draw_covered(
    dst: &mut PixmapMut,
    src: PixmapRef,
    bounds: IntRect,
    inverse: Transform,
    coverage: &[u8],
    clip: Option<&[u8]>,
) {
    let src_width = src.width() as usize;
    let (dst_width, width) = (dst.width() as usize, bounds.width() as usize);
    // The buffers of a pixmap can be longer than its pixels.
    let src_len = src_width * src.height() as usize * 4;
    let dst_len = dst_width * dst.height() as usize * 4;
    let src_data: &[Pixel] = bytemuck::cast_slice(&src.data()[..src_len]);
    let dst_data: &mut [Pixel] = bytemuck::cast_slice_mut(&mut dst.data_mut()[..dst_len]);
    for (y, coverage) in (bounds.top()..).zip(coverage.chunks_exact(width)) {
        let Some(covered) = covered_range(coverage) else {
            continue;
        };
        let start = y as usize * dst_width + bounds.left() as usize;
        let dst_row = &mut dst_data[start..start + width];
        let clip = clip.map(|clip| &clip[start..start + width]);
        let center = y as f32 + 0.5;
        let (row_x, row_y) = (
            center * inverse.kx + inverse.tx,
            center * inverse.sy + inverse.ty,
        );
        for i in covered {
            let (alpha, clip) = (coverage[i], clip.map_or(255, |clip| clip[i]));
            if alpha == 0 || clip == 0 {
                continue;
            }
            let center = (bounds.left() + i as i32) as f32 + 0.5;
            let x = Taps::new(center * inverse.sx + row_x, src.width());
            let y = Taps::new(center * inverse.ky + row_y, src.height());
            let rows = y
                .indices()
                .map(|sy| &src_data[sy as usize * src_width..(sy as usize + 1) * src_width]);
            let dst = &mut dst_row[i];
            if alpha != 255 || clip != 255 {
                // The order in which tiny-skia applies a mask and antialiasing.
                let clip = f32::from(clip) / 255.0;
                let alpha = f32::from(alpha) * UNIT;
                let color = sum(&x, &y, &rows).map(|v| v.clamp(0.0, 1.0) * clip * alpha);
                *dst = blend(color, *dst).0;
                continue;
            }
            let (pixel, close) = blend(sum_rows(&x, &y, &rows), *dst);
            *dst = if close {
                exact(&x, &y, &rows, *dst)
            } else {
                pixel
            };
        }
    }
}

/// The first and the last covered pixel of a row. Skips the rest in blocks.
fn covered_range(coverage: &[u8]) -> Option<std::ops::Range<usize>> {
    const BLOCK: usize = 64;
    let any = |block: &[u8]| block.iter().fold(0, |all, c| all | c) != 0;
    let first = coverage.chunks(BLOCK).position(any)? * BLOCK;
    let last = coverage.chunks(BLOCK).rposition(any)? * BLOCK;
    let start = first + coverage[first..].iter().position(|c| *c != 0)?;
    let end = last + coverage[last..].iter().take(BLOCK).rposition(|c| *c != 0)? + 1;
    Some(start..end)
}

/// Filters each row before combining them. See blend() for the rounding errors.
#[inline(always)]
fn sum_rows(x: &Taps, y: &Taps, rows: &[&[Pixel]; 4]) -> Color {
    let first = x.first as usize;
    let mut color = [0.0; 4];
    let contiguous = x.offsets == [0, 1, 2, 3];
    for (row, wy) in rows.iter().zip(y.weight) {
        let pixels: [Pixel; 4] = if contiguous {
            row[first..first + 4].try_into().unwrap()
        } else {
            x.offsets.map(|v| row[first + usize::from(v)])
        };
        let mut filtered = [0.0; 4];
        for (pixel, wx) in pixels.iter().zip(x.weight) {
            for ch in 0..4 {
                filtered[ch] += f32::from(pixel[ch]) * wx;
            }
        }
        for ch in 0..4 {
            color[ch] += filtered[ch] * wy;
        }
    }
    color.map(|v| v * UNIT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tiny_skia::{FilterQuality, Paint, Pattern, Pixmap, SpreadMode};

    fn random(width: u32, height: u32, mut seed: u32) -> Pixmap {
        let mut image = Pixmap::new(width, height).unwrap();
        for pixel in image.data_mut().chunks_exact_mut(4) {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            pixel.copy_from_slice(&seed.to_le_bytes());
            let alpha = pixel[3];
            for channel in &mut pixel[..3] {
                *channel = (*channel).min(alpha);
            }
        }
        image
    }

    #[test]
    fn matches_pattern_shader_including_rounding_ties() {
        let dst = random(337, 183, 219);
        let bounds = IntRect::from_xywh(13, 7, 321, 169).unwrap();
        for (w, h, sx, sy, tx, ty) in [
            (121, 137, 1.5, 1.5, 75.0, -1.0),
            (500, 327, 0.53, 0.72, 0.25, 7.00001),
            (1, 73, 92.0, 1.95, 1.0, 3.0),
            (23, 1, 4.33, 133.0, -0.3, 0.003),
            (357, 213, 1.0, 0.9999998, 0.0, 0.0),
            (203, 129, 1.5, 1.5, -32.0, -19.0),
            (127, 91, 3.125, 2.5, -21.625, -6.5),
        ] {
            let mut src = random(w, h, w);
            // Exercise transitions between fully opaque and translucent
            // filtered rows, including an odd last column and padded edges.
            let first_half = (h as usize / 2) * w as usize * 4;
            for pixel in src.data_mut()[..first_half].chunks_exact_mut(4) {
                pixel[3] = 255;
            }
            let ts = Transform::from_row(sx, 0.0, 0.0, sy, tx, ty);
            let paint = Paint {
                shader: Pattern::new(
                    src.as_ref(),
                    SpreadMode::Pad,
                    FilterQuality::Bicubic,
                    1.0,
                    ts,
                ),
                ..Default::default()
            };
            let mut expected = dst.clone();
            expected.fill_rect(bounds.to_rect(), &paint, Transform::identity(), None);
            let mut actual = dst.clone();
            draw(
                &mut actual.as_mut(),
                src.as_ref(),
                bounds,
                ts.invert().unwrap(),
            );
            for (i, (a, b)) in actual.pixels().iter().zip(expected.pixels()).enumerate() {
                assert_eq!(a, b, "pixel {i} at {ts:?}");
            }
        }
    }
}

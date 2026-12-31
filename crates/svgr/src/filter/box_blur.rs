// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at http://mozilla.org/MPL/2.0/.

// Based on https://github.com/fschutt/fastblur

#![allow(clippy::needless_range_loop)]

use super::ImageRefMut;
use rgb::RGBA8;
use std::cmp;

const STEPS: usize = 5;

/// Applies a box blur.
///
/// Input image pixels should have a **premultiplied alpha**.
///
/// A negative or zero `sigma_x`/`sigma_y` will disable the blur along that axis.
///
/// If the caller only needs alpha (e.g. a drop shadow), RGB is unspecified.
pub fn apply(sigma_x: f64, sigma_y: f64, src: ImageRefMut, only_alpha: bool) {
    let boxes_horz = create_box_gauss(sigma_x as f32);
    let boxes_vert = create_box_gauss(sigma_y as f32);
    // A huge deviation overflows to a negative size.
    if boxes_horz
        .iter()
        .chain(&boxes_vert)
        .all(|n| (1..=127).contains(n))
    {
        let (width, height) = (src.width as usize, src.height as usize);
        if only_alpha || src.data.iter().all(|p| p.r | p.g | p.b == 0) {
            let mut alpha: Vec<_> = src.data.iter().map(|p| p.a).collect();
            blur::<1>(width, height, &mut alpha, &boxes_horz, &boxes_vert);
            for (p, a) in src.data.iter_mut().zip(alpha) {
                p.a = a;
            }
        } else {
            let rgba = bytemuck::cast_slice_mut(src.data);
            blur::<4>(width, height, rgba, &boxes_horz, &boxes_vert);
        }
    } else {
        blur_large(src, &boxes_horz, &boxes_vert);
    }
}

/// A standalone shadow only needs the alpha plane, including at output.
pub(super) fn blurred_alpha(
    src: &tiny_skia::Pixmap,
    sigma_x: f64,
    sigma_y: f64,
) -> Option<Vec<u8>> {
    let horz = create_box_gauss(sigma_x as f32);
    let vert = create_box_gauss(sigma_y as f32);
    if !horz.iter().chain(&vert).all(|n| (1..=127).contains(n)) {
        return None;
    }
    let mut alpha: Vec<_> = src.pixels().iter().map(|p| p.alpha()).collect();
    blur::<1>(
        src.width() as usize,
        src.height() as usize,
        &mut alpha,
        &horz,
        &vert,
    );
    Some(alpha)
}

fn blur_large(mut src: ImageRefMut, boxes_horz: &[i32; STEPS], boxes_vert: &[i32; STEPS]) {
    let mut backbuf = src.data.to_vec();
    let mut backbuf = ImageRefMut::new(src.width, src.height, &mut backbuf);

    for (box_size_horz, box_size_vert) in boxes_horz.iter().zip(boxes_vert.iter()) {
        let radius_horz = ((box_size_horz - 1) / 2) as usize;
        let radius_vert = ((box_size_vert - 1) / 2) as usize;
        box_blur_impl(radius_horz, radius_vert, &mut backbuf, &mut src);
    }
}

/// For odd window lengths up to 127, round(sum / n) by dividing
/// sum + n/2. The fixed-point reciprocal rounds up by less than
/// 1 / 2^(16 + shift); even at sum = n*255 the error is less than 1/n.
/// The same half-integer gap makes the old f32 rounding exact.
#[derive(Clone, Copy)]
struct Window {
    bias: u16,
    scale: u16,
    shift: u32,
}
impl Window {
    fn new(n: u32) -> Self {
        debug_assert!(n % 2 == 1 && n <= 127);
        // Identity pass, including when only one axis needs a blur.
        if n == 1 {
            return Self {
                bias: 1,
                scale: u16::MAX,
                shift: 0,
            };
        }
        let shift = n.ilog2();
        let scale = (1_u32 << (16 + shift)).div_ceil(n) as u16;
        Self {
            bias: (n / 2) as u16,
            scale,
            shift,
        }
    }
    #[inline(always)]
    fn avg(self, s: u16) -> u16 {
        let hi = ((u32::from(s.wrapping_add(self.bias)) * u32::from(self.scale)) >> 16) as u16;
        hi >> self.shift
    }
}

/// Five paired vertical and horizontal passes. A row of prefix sums replaces
/// the full intermediate image between the two axes. The hot loops have
/// contiguous independent loads and stores and vectorize without intrinsics.
fn blur<const C: usize>(
    width: usize,
    height: usize,
    data: &mut [u8],
    horz: &[i32; STEPS],
    vert: &[i32; STEPS],
) {
    let row_len = width * C;
    // Sparse alpha is common for drop shadows. Sample a few pixels before
    // paying for per-row differences. This choice only affects speed.
    let sparse = C == 1
        && width >= 384
        && data
            .chunks_exact((data.len() / 64).max(1))
            .filter(|chunk| matches!(chunk[0], 0 | 255))
            .count()
            >= 32;
    let mut sums = vec![0_u16; row_len];
    let mut prefix = vec![0_u16; row_len + *horz.iter().max().unwrap() as usize * C];
    let zero = vec![0_u8; row_len];
    // STEPS is odd, so the last pass writes back to data.
    let mut buf = data.to_vec();
    let mut src = &mut buf[..];
    let mut dst = data;
    for (&hx, &vy) in horz.iter().zip(vert) {
        sums.fill(0);
        let (rx, ry) = (hx as usize / 2, vy as usize / 2);
        let (x, y) = (Window::new(hx as u32), Window::new(vy as u32));
        let first = (1 + rx) * C;
        prefix[..first].fill(0);
        let row = |j: usize| &src[j * row_len..(j + 1) * row_len];
        for j in 0..ry.min(height) {
            for (sum, val) in sums.iter_mut().zip(row(j)) {
                *sum += u16::from(*val);
            }
        }
        let mut previous: Option<&[u8]> = None;
        for (j, out) in dst.chunks_exact_mut(row_len).enumerate() {
            let above = if j > ry { row(j - ry - 1) } else { &zero };
            let below = if j + ry < height { row(j + ry) } else { &zero };
            // Sliding the window by equal rows cannot change any of its
            // sums. This is common inside silhouettes and solid regions.
            if let Some(last) = previous.filter(|_| above == below) {
                out.copy_from_slice(last);
                previous = Some(out);
                continue;
            }

            let mut update = |out: &mut [u8], left: usize, right: usize| {
                let from = left.saturating_sub(rx * C);
                let to = (right + rx * C).min(row_len);
                let len = to - from;
                // One vertical window for each channel of the row.
                let values = &mut prefix[first..first + len];
                for (((sum, val), lo), hi) in sums[from..to]
                    .iter_mut()
                    .zip(values.iter_mut())
                    .zip(&above[from..to])
                    .zip(&below[from..to])
                {
                    *sum = sum
                        .wrapping_add(u16::from(*hi))
                        .wrapping_sub(u16::from(*lo));
                    *val = y.avg(*sum);
                }
                // Wrapping prefix sums fit in 16 bits because only their
                // difference across one window is needed.
                let mut total = [0u16; C];
                for p in values.as_chunks_mut::<C>().0 {
                    for c in 0..C {
                        total[c] = total[c].wrapping_add(p[c]);
                    }
                    *p = total;
                }
                prefix[first + len..first + len + rx * C]
                    .as_chunks_mut::<C>()
                    .0
                    .fill(total);
                for ((out, start), end) in out
                    .iter_mut()
                    .zip(&prefix[left - from..])
                    .zip(&prefix[hx as usize * C + left - from..])
                {
                    *out = x.avg(end.wrapping_sub(*start)) as u8;
                }
            };
            if let Some(last) = previous.filter(|_| sparse) {
                let mut drawn = 0;
                changed_ranges(above, below, rx, |left, right| {
                    out[drawn..left].copy_from_slice(&last[drawn..left]);
                    update(&mut out[left..right], left, right);
                    drawn = right;
                });
                out[drawn..].copy_from_slice(&last[drawn..]);
            } else {
                update(out, 0, row_len);
            }
            previous = Some(out);
        }
        std::mem::swap(&mut src, &mut dst);
    }
}

/// A changed vertical sum affects only the outputs within one horizontal
/// radius. To compute them, the caller reads up to two radii out from the
/// change. Merge nearby spans so no input window is updated twice.
#[inline]
fn changed_ranges(above: &[u8], below: &[u8], radius: usize, mut update: impl FnMut(usize, usize)) {
    const BLOCK: usize = 32;
    let (a, tail_a) = above.as_chunks::<BLOCK>();
    let (b, tail_b) = below.as_chunks::<BLOCK>();
    let mut changes = a
        .iter()
        .zip(b)
        .map(|(a, b)| a != b)
        .chain([tail_a != tail_b])
        .enumerate()
        .filter_map(|(i, changed)| changed.then_some(i * BLOCK))
        .peekable();
    while let Some(start) = changes.next() {
        let mut end = start + BLOCK;
        // Two short prefix sums cost more than one slightly longer one.
        while let Some(&next) = changes.peek() {
            if next > end + 4 * radius + 2 * BLOCK {
                break;
            }
            end = next + BLOCK;
            changes.next();
        }
        update(
            start.saturating_sub(radius),
            (end + radius).min(above.len()),
        );
    }
}

/// The furthest pixel any of the successive box passes can reach.
pub(super) fn radius(sigma: f32) -> Option<i32> {
    create_box_gauss(sigma)
        .into_iter()
        .try_fold(0i32, |total, n| total.checked_add((n - 1) / 2))
}

#[inline(never)]
fn create_box_gauss(sigma: f32) -> [i32; STEPS] {
    if sigma > 0.0 {
        let n_float = STEPS as f32;

        // Ideal averaging filter width
        let w_ideal = (12.0 * sigma * sigma / n_float).sqrt() + 1.0;
        let mut wl = w_ideal.floor() as i32;
        if wl % 2 == 0 {
            wl -= 1;
        }

        // A huge sigma saturates `wl`.
        let wu = wl.saturating_add(2);

        let wl_float = wl as f32;
        let m_ideal = (12.0 * sigma * sigma
            - n_float * wl_float * wl_float
            - 4.0 * n_float * wl_float
            - 3.0 * n_float)
            / (-4.0 * wl_float - 4.0);
        let m = m_ideal.round() as usize;

        let mut sizes = [0; STEPS];
        for i in 0..STEPS {
            if i < m {
                sizes[i] = wl;
            } else {
                sizes[i] = wu;
            }
        }

        sizes
    } else {
        [1; STEPS]
    }
}

#[inline]
fn box_blur_impl(
    blur_radius_horz: usize,
    blur_radius_vert: usize,
    backbuf: &mut ImageRefMut,
    frontbuf: &mut ImageRefMut,
) {
    box_blur_vert(blur_radius_vert, frontbuf, backbuf);
    box_blur_horz(blur_radius_horz, backbuf, frontbuf);
}

/// Every output pixel is the average of the `2 * radius + 1` pixels around it along one
/// axis, pixels outside of the image count as transparent black. The window sums are kept
/// for a whole row at once, so both passes walk the memory in order.
#[inline]
fn box_blur_vert(blur_radius: usize, backbuf: &ImageRefMut, frontbuf: &mut ImageRefMut) {
    if blur_radius == 0 {
        frontbuf.data.copy_from_slice(backbuf.data);
        return;
    }

    let width = backbuf.width as usize;
    let height = backbuf.height as usize;
    let iarr = 1.0 / (blur_radius + blur_radius + 1) as f32;
    let row = |y: usize| &backbuf.data[y * width..(y + 1) * width];

    let mut sums = vec![[0i32; 4]; width];
    for y in 0..cmp::min(blur_radius, height) {
        add_row(&mut sums, row(y));
    }

    for y in 0..height {
        if y + blur_radius < height {
            add_row(&mut sums, row(y + blur_radius));
        }

        let out = &mut frontbuf.data[y * width..(y + 1) * width];
        for (pixel, sum) in out.iter_mut().zip(&sums) {
            *pixel = average(sum, iarr);
        }

        if y >= blur_radius {
            sub_row(&mut sums, row(y - blur_radius));
        }
    }
}

#[inline]
fn box_blur_horz(blur_radius: usize, backbuf: &ImageRefMut, frontbuf: &mut ImageRefMut) {
    if blur_radius == 0 {
        frontbuf.data.copy_from_slice(backbuf.data);
        return;
    }

    let width = backbuf.width as usize;
    let height = backbuf.height as usize;
    let iarr = 1.0 / (blur_radius + blur_radius + 1) as f32;

    for y in 0..height {
        let src = &backbuf.data[y * width..(y + 1) * width];
        let out = &mut frontbuf.data[y * width..(y + 1) * width];

        let mut sum = [0i32; 4];
        for pixel in &src[..cmp::min(blur_radius, width)] {
            add(&mut sum, pixel);
        }

        for x in 0..width {
            if x + blur_radius < width {
                add(&mut sum, &src[x + blur_radius]);
            }
            out[x] = average(&sum, iarr);
            if x >= blur_radius {
                sub(&mut sum, &src[x - blur_radius]);
            }
        }
    }
}

#[inline(always)]
fn add(sum: &mut [i32; 4], pixel: &RGBA8) {
    sum[0] += pixel.r as i32;
    sum[1] += pixel.g as i32;
    sum[2] += pixel.b as i32;
    sum[3] += pixel.a as i32;
}

#[inline(always)]
fn sub(sum: &mut [i32; 4], pixel: &RGBA8) {
    sum[0] -= pixel.r as i32;
    sum[1] -= pixel.g as i32;
    sum[2] -= pixel.b as i32;
    sum[3] -= pixel.a as i32;
}

#[inline]
fn add_row(sums: &mut [[i32; 4]], row: &[RGBA8]) {
    for (sum, pixel) in sums.iter_mut().zip(row) {
        add(sum, pixel);
    }
}

#[inline]
fn sub_row(sums: &mut [[i32; 4]], row: &[RGBA8]) {
    for (sum, pixel) in sums.iter_mut().zip(row) {
        sub(sum, pixel);
    }
}

#[inline(always)]
fn average(sum: &[i32; 4], iarr: f32) -> RGBA8 {
    RGBA8 {
        r: round(sum[0] as f32 * iarr) as u8,
        g: round(sum[1] as f32 * iarr) as u8,
        b: round(sum[2] as f32 * iarr) as u8,
        a: round(sum[3] as f32 * iarr) as u8,
    }
}

/// Fast rounding for x <= 2^23.
/// This is orders of magnitude faster than built-in rounding intrinsic.
///
/// Source: https://stackoverflow.com/a/42386149/585725
#[inline]
fn round(mut x: f32) -> f32 {
    x += 12582912.0;
    x -= 12582912.0;
    x
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_short_window_averages_match_the_float_converter() {
        for n in (1..=127).step_by(2) {
            let window = Window::new(n);
            let inv = 1.0 / n as f32;
            for sum in 0..=(255 * n) as u16 {
                assert_eq!(window.avg(sum), round(sum as f32 * inv) as u16);
            }
        }
    }

    #[test]
    fn sparse_alpha_spans_match_full_width_blur() {
        // Moving edges, an odd tail, and isolated changes near the center.
        // Large radii merge the spans. Smaller radii leave gaps to copy.
        let (w, h) = (809, 113);
        let input: Vec<_> = (0..w * h)
            .map(|i| {
                let (x, y) = (i % w, i / w);
                let a = if x < y || x + y >= w {
                    255
                } else if x == (w + y) / 2 {
                    137
                } else {
                    0
                };
                RGBA8::new(0, 0, 0, a)
            })
            .collect();
        for (sx, sy) in [(0.0, 5.0), (3.0, 0.0), (12.0, 9.0), (60.0, 17.0)] {
            let mut expected = input.clone();
            blur_large(
                ImageRefMut::new(w, h, &mut expected),
                &create_box_gauss(sx as f32),
                &create_box_gauss(sy as f32),
            );
            let mut actual = input.clone();
            apply(sx, sy, ImageRefMut::new(w, h, &mut actual), true);
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn short_windows_match_the_wide_sum_passes() {
        for (w, h) in [(1, 1), (4, 17), (73, 9), (511, 143)] {
            for (sx, sy) in [(0., 7.), (2.5, 0.), (5., 8.75), (80., 33.)] {
                let input: Vec<_> = (0..w * h)
                    .map(|i: u32| {
                        // Equal rows inside the middle band, noisy rows outside.
                        let row = i / w;
                        let seed = if (h / 4..3 * h / 4).contains(&row) {
                            i % w
                        } else {
                            i
                        };
                        let v = seed.wrapping_mul(0x9e37_79b1).rotate_right(3);
                        let [r, g, b, a] = v.to_le_bytes();
                        RGBA8::new(r, g, b, a)
                    })
                    .collect();
                let mut expected = input.clone();
                blur_large(
                    ImageRefMut::new(w, h, &mut expected),
                    &create_box_gauss(sx as f32),
                    &create_box_gauss(sy as f32),
                );
                let mut rgba = input.clone();
                apply(sx, sy, ImageRefMut::new(w, h, &mut rgba), false);
                assert_eq!(rgba, expected);
                let mut alpha = input;
                apply(sx, sy, ImageRefMut::new(w, h, &mut alpha), true);
                assert!(alpha.iter().zip(expected).all(|(a, e)| a.a == e.a));
            }
        }
    }

    fn sub_u8(c1: u8, c2: u8) -> isize {
        c1 as isize - c2 as isize
    }

    #[inline]
    fn box_blur_vert_reference(
        blur_radius: usize,
        backbuf: &ImageRefMut,
        frontbuf: &mut ImageRefMut,
    ) {
        if blur_radius == 0 {
            frontbuf.data.copy_from_slice(backbuf.data);
            return;
        }

        let width = backbuf.width as usize;
        let height = backbuf.height as usize;

        let iarr = 1.0 / (blur_radius + blur_radius + 1) as f32;
        let blur_radius_prev = blur_radius as isize - height as isize;
        let blur_radius_next = blur_radius as isize + 1;

        for i in 0..width {
            let col_start = i; //inclusive
            let col_end = i + width * (height - 1); //inclusive
            let mut ti = i;
            let mut li = ti;
            let mut ri = ti + blur_radius * width;

            let fv = RGBA8::default();
            let lv = RGBA8::default();

            let mut val_r = blur_radius_next * (fv.r as isize);
            let mut val_g = blur_radius_next * (fv.g as isize);
            let mut val_b = blur_radius_next * (fv.b as isize);
            let mut val_a = blur_radius_next * (fv.a as isize);

            // Get the pixel at the specified index, or the first pixel of the column
            // if the index is beyond the top edge of the image
            let get_top = |i| {
                if i < col_start {
                    fv
                } else {
                    backbuf.data[i]
                }
            };

            // Get the pixel at the specified index, or the last pixel of the column
            // if the index is beyond the bottom edge of the image
            let get_bottom = |i| {
                if i > col_end {
                    lv
                } else {
                    backbuf.data[i]
                }
            };

            for j in 0..cmp::min(blur_radius, height) {
                let bb = backbuf.data[ti + j * width];
                val_r += bb.r as isize;
                val_g += bb.g as isize;
                val_b += bb.b as isize;
                val_a += bb.a as isize;
            }
            if blur_radius > height {
                val_r += blur_radius_prev * (lv.r as isize);
                val_g += blur_radius_prev * (lv.g as isize);
                val_b += blur_radius_prev * (lv.b as isize);
                val_a += blur_radius_prev * (lv.a as isize);
            }

            for _ in 0..cmp::min(height, blur_radius + 1) {
                let bb = get_bottom(ri);
                ri += width;
                val_r += sub_u8(bb.r, fv.r);
                val_g += sub_u8(bb.g, fv.g);
                val_b += sub_u8(bb.b, fv.b);
                val_a += sub_u8(bb.a, fv.a);

                frontbuf.data[ti] = RGBA8 {
                    r: round(val_r as f32 * iarr) as u8,
                    g: round(val_g as f32 * iarr) as u8,
                    b: round(val_b as f32 * iarr) as u8,
                    a: round(val_a as f32 * iarr) as u8,
                };
                ti += width;
            }

            if height <= blur_radius {
                // otherwise `(height - blur_radius)` will underflow
                continue;
            }

            for _ in (blur_radius + 1)..(height - blur_radius) {
                let bb1 = backbuf.data[ri];
                ri += width;
                let bb2 = backbuf.data[li];
                li += width;

                val_r += sub_u8(bb1.r, bb2.r);
                val_g += sub_u8(bb1.g, bb2.g);
                val_b += sub_u8(bb1.b, bb2.b);
                val_a += sub_u8(bb1.a, bb2.a);

                frontbuf.data[ti] = RGBA8 {
                    r: round(val_r as f32 * iarr) as u8,
                    g: round(val_g as f32 * iarr) as u8,
                    b: round(val_b as f32 * iarr) as u8,
                    a: round(val_a as f32 * iarr) as u8,
                };
                ti += width;
            }

            for _ in 0..cmp::min(height - blur_radius - 1, blur_radius) {
                let bb = get_top(li);
                li += width;

                val_r += sub_u8(lv.r, bb.r);
                val_g += sub_u8(lv.g, bb.g);
                val_b += sub_u8(lv.b, bb.b);
                val_a += sub_u8(lv.a, bb.a);

                frontbuf.data[ti] = RGBA8 {
                    r: round(val_r as f32 * iarr) as u8,
                    g: round(val_g as f32 * iarr) as u8,
                    b: round(val_b as f32 * iarr) as u8,
                    a: round(val_a as f32 * iarr) as u8,
                };
                ti += width;
            }
        }
    }

    #[inline]
    fn box_blur_horz_reference(
        blur_radius: usize,
        backbuf: &ImageRefMut,
        frontbuf: &mut ImageRefMut,
    ) {
        if blur_radius == 0 {
            frontbuf.data.copy_from_slice(backbuf.data);
            return;
        }

        let width = backbuf.width as usize;
        let height = backbuf.height as usize;

        let iarr = 1.0 / (blur_radius + blur_radius + 1) as f32;
        let blur_radius_prev = blur_radius as isize - width as isize;
        let blur_radius_next = blur_radius as isize + 1;

        for i in 0..height {
            let row_start = i * width; // inclusive
            let row_end = (i + 1) * width - 1; // inclusive
            let mut ti = i * width; // VERTICAL: $i;
            let mut li = ti;
            let mut ri = ti + blur_radius;

            let fv = RGBA8::default();
            let lv = RGBA8::default();

            let mut val_r = blur_radius_next * (fv.r as isize);
            let mut val_g = blur_radius_next * (fv.g as isize);
            let mut val_b = blur_radius_next * (fv.b as isize);
            let mut val_a = blur_radius_next * (fv.a as isize);

            // Get the pixel at the specified index, or the first pixel of the row
            // if the index is beyond the left edge of the image
            let get_left = |i| {
                if i < row_start {
                    fv
                } else {
                    backbuf.data[i]
                }
            };

            // Get the pixel at the specified index, or the last pixel of the row
            // if the index is beyond the right edge of the image
            let get_right = |i| {
                if i > row_end {
                    lv
                } else {
                    backbuf.data[i]
                }
            };

            for j in 0..cmp::min(blur_radius, width) {
                let bb = backbuf.data[ti + j]; // VERTICAL: ti + j * width
                val_r += bb.r as isize;
                val_g += bb.g as isize;
                val_b += bb.b as isize;
                val_a += bb.a as isize;
            }
            if blur_radius > width {
                val_r += blur_radius_prev * (lv.r as isize);
                val_g += blur_radius_prev * (lv.g as isize);
                val_b += blur_radius_prev * (lv.b as isize);
                val_a += blur_radius_prev * (lv.a as isize);
            }

            // Process the left side where we need pixels from beyond the left edge
            for _ in 0..cmp::min(width, blur_radius + 1) {
                let bb = get_right(ri);
                ri += 1;
                val_r += sub_u8(bb.r, fv.r);
                val_g += sub_u8(bb.g, fv.g);
                val_b += sub_u8(bb.b, fv.b);
                val_a += sub_u8(bb.a, fv.a);

                frontbuf.data[ti] = RGBA8 {
                    r: round(val_r as f32 * iarr) as u8,
                    g: round(val_g as f32 * iarr) as u8,
                    b: round(val_b as f32 * iarr) as u8,
                    a: round(val_a as f32 * iarr) as u8,
                };
                ti += 1; // VERTICAL : ti += width, same with the other areas
            }

            if width <= blur_radius {
                // otherwise `(width - blur_radius)` will underflow
                continue;
            }

            // Process the middle where we know we won't bump into borders
            // without the extra indirection of get_left/get_right. This is faster.
            for _ in (blur_radius + 1)..(width - blur_radius) {
                let bb1 = backbuf.data[ri];
                ri += 1;
                let bb2 = backbuf.data[li];
                li += 1;

                val_r += sub_u8(bb1.r, bb2.r);
                val_g += sub_u8(bb1.g, bb2.g);
                val_b += sub_u8(bb1.b, bb2.b);
                val_a += sub_u8(bb1.a, bb2.a);

                frontbuf.data[ti] = RGBA8 {
                    r: round(val_r as f32 * iarr) as u8,
                    g: round(val_g as f32 * iarr) as u8,
                    b: round(val_b as f32 * iarr) as u8,
                    a: round(val_a as f32 * iarr) as u8,
                };
                ti += 1;
            }

            // Process the right side where we need pixels from beyond the right edge
            for _ in 0..cmp::min(width - blur_radius - 1, blur_radius) {
                let bb = get_left(li);
                li += 1;

                val_r += sub_u8(lv.r, bb.r);
                val_g += sub_u8(lv.g, bb.g);
                val_b += sub_u8(lv.b, bb.b);
                val_a += sub_u8(lv.a, bb.a);

                frontbuf.data[ti] = RGBA8 {
                    r: round(val_r as f32 * iarr) as u8,
                    g: round(val_g as f32 * iarr) as u8,
                    b: round(val_b as f32 * iarr) as u8,
                    a: round(val_a as f32 * iarr) as u8,
                };
                ti += 1;
            }
        }
    }

    #[test]
    fn matches_the_column_walking_implementation() {
        let mut seed = 0x1234_5678u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };

        for (width, height) in [(1, 1), (3, 7), (17, 5), (64, 48), (5, 90)] {
            let data: Vec<RGBA8> = (0..width * height)
                .map(|_| {
                    let v = next();
                    RGBA8::new(v as u8, (v >> 8) as u8, (v >> 16) as u8, (v >> 24) as u8)
                })
                .collect();

            for radius in [1, 2, 3, 4, 6, 20, 100] {
                let mut src = data.clone();
                let src = ImageRefMut::new(width, height, &mut src);

                let mut expected = vec![RGBA8::default(); data.len()];
                let mut actual = vec![RGBA8::default(); data.len()];
                {
                    let mut expected = ImageRefMut::new(width, height, &mut expected);
                    let mut actual = ImageRefMut::new(width, height, &mut actual);
                    box_blur_vert_reference(radius, &src, &mut expected);
                    box_blur_vert(radius, &src, &mut actual);
                }
                assert_eq!(expected, actual, "vertical {width}x{height} r{radius}");

                {
                    let mut expected = ImageRefMut::new(width, height, &mut expected);
                    let mut actual = ImageRefMut::new(width, height, &mut actual);
                    box_blur_horz_reference(radius, &src, &mut expected);
                    box_blur_horz(radius, &src, &mut actual);
                }
                assert_eq!(expected, actual, "horizontal {width}x{height} r{radius}");
            }
        }
    }
}

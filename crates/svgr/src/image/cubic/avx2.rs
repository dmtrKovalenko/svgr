//! Complete two bicubic samples at a time. Each 128-bit lane holds one RGBA pixel.

use std::arch::x86_64::*;

use super::{exact, Color, Pixel, Taps, UNIT};

#[target_feature(enable = "avx2")]
pub(super) fn horizontal(src: &[Pixel], taps: &[Taps], dst: &mut [Color]) -> bool {
    // Collect the alpha bits from the source loads already needed by
    // the filter. Each of the eight pixel lanes must retain all its bits.
    let mut opaque = _mm256_set1_epi8(-1);
    let mut scalar_opaque = true;
    let contiguous = |t: &Taps| t.offsets == [0, 1, 2, 3];
    let (columns, tail) = taps.as_chunks::<2>();
    let (outputs, rest) = dst.as_chunks_mut::<2>();
    for (x, out) in columns.iter().zip(outputs) {
        if !contiguous(&x[0]) || !contiguous(&x[1]) {
            scalar_opaque &= super::horizontal(src, x, out);
            continue;
        }
        let first = &src[x[0].first as usize..][..4];
        let second = &src[x[1].first as usize..][..4];
        // SAFETY: Each source slice has four RGBA pixels, each weight
        // array has four floats and out has eight floats. Unaligned access.
        unsafe {
            let input = _mm256_set_m128i(
                _mm_loadu_si128(second.as_ptr().cast()),
                _mm_loadu_si128(first.as_ptr().cast()),
            );
            opaque = _mm256_and_si256(opaque, input);
            let weights = _mm256_set_m128(
                _mm_loadu_ps(x[1].weight.as_ptr()),
                _mm_loadu_ps(x[0].weight.as_ptr()),
            );
            // Extract a single RGBA pixel as four u32 channels in each lane.
            let term = |k: i8, w| {
                let mask = _mm_setr_epi8(
                    k,
                    -1,
                    -1,
                    -1,
                    k + 1,
                    -1,
                    -1,
                    -1,
                    k + 2,
                    -1,
                    -1,
                    -1,
                    k + 3,
                    -1,
                    -1,
                    -1,
                );
                let values = _mm256_shuffle_epi8(input, _mm256_broadcastsi128_si256(mask));
                _mm256_mul_ps(_mm256_cvtepi32_ps(values), w)
            };
            let a = term(0, _mm256_permute_ps(weights, 0));
            let b = term(4, _mm256_permute_ps(weights, 0x55));
            let c = term(8, _mm256_permute_ps(weights, 0xaa));
            let d = term(12, _mm256_permute_ps(weights, 0xff));
            let sum = _mm256_add_ps(_mm256_add_ps(_mm256_add_ps(a, b), c), d);
            _mm256_storeu_ps(
                out.as_mut_ptr().cast(),
                _mm256_mul_ps(sum, _mm256_set1_ps(UNIT)),
            );
        }
    }
    scalar_opaque &= super::horizontal(src, tail, rest);
    scalar_opaque && _mm256_testc_si256(opaque, _mm256_set1_epi32(0xff00_0000u32 as i32)) != 0
}

#[target_feature(enable = "avx2")]
pub(super) fn vertical<const OPAQUE: bool>(
    dst: &mut [Pixel],
    rows: [&[Color]; 4],
    x: &[Taps],
    y: &Taps,
    inputs: &[&[Pixel]; 4],
) -> usize {
    let done = dst.len() & !1;
    assert!(rows.iter().all(|r| r.len() >= done));
    let w = y.weight.map(|v| _mm256_set1_ps(v));
    let one = _mm256_set1_ps(1.0);
    let unit = _mm256_set1_ps(UNIT);
    let bias = _mm256_set1_ps(8388608.0);
    let bytes = _mm256_broadcastsi128_si256(_mm_setr_epi8(
        0, 4, 8, 12, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1,
    ));
    for (pair, dst) in dst.as_chunks_mut::<2>().0.iter_mut().enumerate() {
        let i = pair * 2;
        // SAFETY: i + 2 <= done, checked against all input rows. The
        // destination chunk contains two RGBA pixels. Loads are unaligned.
        let color = unsafe {
            let term =
                |k: usize| _mm256_mul_ps(_mm256_loadu_ps(rows[k].as_ptr().add(i).cast()), w[k]);
            _mm256_add_ps(
                _mm256_add_ps(_mm256_add_ps(term(0), term(1)), term(2)),
                term(3),
            )
        };
        let color = _mm256_min_ps(_mm256_max_ps(color, _mm256_setzero_ps()), one);
        let blended = if OPAQUE {
            color
        } else {
            // SAFETY: dst is a chunk of two RGBA pixels.
            let bg = unsafe { _mm256_cvtepu8_epi32(_mm_loadl_epi64(dst.as_ptr().cast())) };
            let background = _mm256_mul_ps(_mm256_cvtepi32_ps(bg), unit);
            let inv = _mm256_sub_ps(one, _mm256_permute_ps(color, 0xff));
            _mm256_min_ps(_mm256_add_ps(_mm256_mul_ps(background, inv), color), one)
        };
        let v = _mm256_mul_ps(blended, _mm256_set1_ps(255.0));

        // As in blend(), keep the integer in the low byte and test for
        // values near a rounding boundary before overwriting the background.
        let rounded = _mm256_add_ps(v, bias);
        let distance = _mm256_sub_ps(v, _mm256_sub_ps(rounded, bias));
        let abs = _mm256_andnot_ps(_mm256_set1_ps(-0.0), distance);
        // Mitchell weights sum to one. With f32 rounding, an opaque
        // sample can still receive a tiny contribution from the backdrop.
        // Include the actual backdrop in the exact repair, even for these rows.

        let close =
            _mm256_movemask_ps(_mm256_cmp_ps(abs, _mm256_set1_ps(super::CLOSE), _CMP_GE_OQ));
        let packed = _mm256_shuffle_epi8(_mm256_castps_si256(rounded), bytes);
        let packed = _mm_unpacklo_epi32(
            _mm256_castsi256_si128(packed),
            _mm256_extracti128_si256(packed, 1),
        );
        let mut output: [Pixel; 2] = bytemuck::cast(_mm_cvtsi128_si64(packed));
        if close & 15 != 0 {
            output[0] = exact(&x[i], y, inputs, dst[0]);
        }
        if close & 240 != 0 {
            output[1] = exact(&x[i + 1], y, inputs, dst[1]);
        }
        *dst = output;
    }
    done
}

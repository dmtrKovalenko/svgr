//! Source-over on eight interleaved RGBA pixels at a time.

use std::arch::x86_64::*;

/// At opacity one, round(s + d*(255-a)/255) cannot hit a tie: 255 is odd.
/// The nearest half-integer is at least 1/510 away, more than the error of
/// the original floating-point operations. Work on packed byte pairs.
#[target_feature(enable = "avx2")]
#[inline]
fn blend(src: __m256i, dst: __m256i) -> __m256i {
    let alpha = _mm256_setr_epi8(
        3, -1, 3, -1, 7, -1, 7, -1, 11, -1, 11, -1, 15, -1, 15, -1, 3, -1, 3, -1, 7, -1, 7, -1, 11,
        -1, 11, -1, 15, -1, 15, -1,
    );
    let inv = _mm256_shuffle_epi8(_mm256_xor_si256(src, _mm256_set1_epi8(-1)), alpha);
    let scale = |d| {
        let v = _mm256_mullo_epi16(d, inv);
        // round(v/255) = ((v + 128) * 257) >> 16.
        _mm256_mulhi_epu16(
            _mm256_add_epi16(v, _mm256_set1_epi16(128)),
            _mm256_set1_epi16(257),
        )
    };
    let rb = scale(_mm256_and_si256(dst, _mm256_set1_epi16(255)));
    let ga = scale(_mm256_srli_epi16(dst, 8));
    let d = _mm256_or_si256(rb, _mm256_slli_epi16(ga, 8));
    _mm256_adds_epu8(src, d)
}

/// Fractional opacity can land on a rounding tie. Keep the floating-point
/// operations in the same order as the scalar renderer, including the final
/// round-to-even. The unsigned pack clamps out-of-range channels.
#[target_feature(enable = "avx2")]
#[inline]
fn fade(src: __m256i, dst: __m256i, opacity: __m256) -> __m256i {
    let zero = _mm256_setzero_si256();
    let unit = _mm256_set1_ps(1.0 / 255.0);
    let pair = |s, d| {
        let s = _mm256_mul_ps(_mm256_mul_ps(_mm256_cvtepi32_ps(s), unit), opacity);
        let d = _mm256_mul_ps(_mm256_cvtepi32_ps(d), unit);
        let inv = _mm256_sub_ps(_mm256_set1_ps(1.0), _mm256_permute_ps(s, 0xff));
        let out = _mm256_add_ps(_mm256_mul_ps(d, inv), s);
        _mm256_cvtps_epi32(_mm256_mul_ps(out, _mm256_set1_ps(255.0)))
    };
    let half = |s, d| {
        let lo = pair(
            _mm256_unpacklo_epi16(s, zero),
            _mm256_unpacklo_epi16(d, zero),
        );
        let hi = pair(
            _mm256_unpackhi_epi16(s, zero),
            _mm256_unpackhi_epi16(d, zero),
        );
        _mm256_packs_epi32(lo, hi)
    };
    let lo = half(
        _mm256_unpacklo_epi8(src, zero),
        _mm256_unpacklo_epi8(dst, zero),
    );
    let hi = half(
        _mm256_unpackhi_epi8(src, zero),
        _mm256_unpackhi_epi8(dst, zero),
    );
    _mm256_packus_epi16(lo, hi)
}

#[target_feature(enable = "avx2")]
pub(super) fn row(dst: &mut [u8], src: &[u8], opacity: f32) {
    let alpha = _mm256_set1_epi32(0xff00_0000u32 as i32);
    let (s, tail) = src.as_chunks::<32>();
    let (d, rest) = dst.as_chunks_mut::<32>();
    for (src, dst) in s.iter().zip(d) {
        // SAFETY: The two chunks each contain 32 bytes. All accesses are unaligned.
        unsafe {
            let src = _mm256_loadu_si256(src.as_ptr().cast());
            if _mm256_testz_si256(src, alpha) != 0 {
                continue;
            }
            let out = if opacity == 1.0 && _mm256_testc_si256(src, alpha) != 0 {
                src
            } else {
                // Ignore RGB at alpha zero even for malformed premultiplied images.
                let clear =
                    _mm256_cmpeq_epi32(_mm256_and_si256(src, alpha), _mm256_setzero_si256());
                let src = _mm256_andnot_si256(clear, src);
                let dst = _mm256_loadu_si256(dst.as_ptr().cast());
                if opacity == 1.0 {
                    blend(src, dst)
                } else {
                    fade(src, dst, _mm256_set1_ps(opacity))
                }
            };
            _mm256_storeu_si256(dst.as_mut_ptr().cast(), out);
        }
    }
    super::blend_row(rest, tail, opacity);
}

/// Bilinear source-over at a fixed offset. Each row includes one extra
/// source pixel on the left. The caller handles the transparent borders.
#[target_feature(enable = "avx2")]
pub(super) fn translated_row(
    dst: &mut [u8],
    current: &[u8],
    above: &[u8],
    wx: u32,
    wy: u32,
    opacity: u32,
) {
    let zero = _mm256_setzero_si256();
    let x = _mm256_set1_epi16(wx as i16);
    let y = _mm256_set1_epi32(((wy << 16) | (256 - wy)) as i32);
    let bias = _mm256_set1_epi32((128 << 16) + 32768);
    let alpha = _mm256_set1_epi32(0xff00_0000u32 as i32);
    let interpolate = |a, b, c, d| {
        // Center horizontal sums on 128 so the vertical multiply-add
        // can take signed i16 inputs. No intermediate rounding.
        let horizontal = |right, left| {
            let base = _mm256_slli_epi16(_mm256_sub_epi16(right, _mm256_set1_epi16(128)), 8);
            _mm256_add_epi16(base, _mm256_mullo_epi16(_mm256_sub_epi16(left, right), x))
        };
        let lo = horizontal(a, b);
        let hi = horizontal(c, d);
        let vertical =
            |pairs| _mm256_srli_epi32(_mm256_add_epi32(_mm256_madd_epi16(pairs, y), bias), 16);
        let values = _mm256_packs_epi32(
            vertical(_mm256_unpacklo_epi16(lo, hi)),
            vertical(_mm256_unpackhi_epi16(lo, hi)),
        );
        if opacity == 255 {
            values
        } else {
            let v = _mm256_mullo_epi16(values, _mm256_set1_epi16(opacity as i16));
            _mm256_mulhi_epu16(
                _mm256_add_epi16(v, _mm256_set1_epi16(128)),
                _mm256_set1_epi16(257),
            )
        }
    };
    for (i, out) in dst.as_chunks_mut::<32>().0.iter_mut().enumerate() {
        let current = &current[i * 32..][..36];
        let above = &above[i * 32..][..36];
        // SAFETY: Both inputs contain 32 bytes at offsets 0 and 4, and
        // the output chunk has 32 bytes. No alignment is required.
        unsafe {
            let a = _mm256_loadu_si256(current.as_ptr().add(4).cast());
            let b = _mm256_loadu_si256(current.as_ptr().cast());
            let c = _mm256_loadu_si256(above.as_ptr().add(4).cast());
            let d = _mm256_loadu_si256(above.as_ptr().cast());
            let active = _mm256_or_si256(_mm256_or_si256(a, b), _mm256_or_si256(c, d));
            if _mm256_testz_si256(active, alpha) != 0 {
                continue;
            }
            let lo = interpolate(
                _mm256_unpacklo_epi8(a, zero),
                _mm256_unpacklo_epi8(b, zero),
                _mm256_unpacklo_epi8(c, zero),
                _mm256_unpacklo_epi8(d, zero),
            );
            let hi = interpolate(
                _mm256_unpackhi_epi8(a, zero),
                _mm256_unpackhi_epi8(b, zero),
                _mm256_unpackhi_epi8(c, zero),
                _mm256_unpackhi_epi8(d, zero),
            );
            let src = _mm256_packus_epi16(lo, hi);
            let clear = _mm256_cmpeq_epi32(_mm256_and_si256(src, alpha), zero);
            let src = _mm256_andnot_si256(clear, src);
            let dst = _mm256_loadu_si256(out.as_ptr().cast());
            _mm256_storeu_si256(out.as_mut_ptr().cast(), blend(src, dst));
        }
    }
}

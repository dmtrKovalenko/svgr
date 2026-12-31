//! Fast paths for the interior and exterior of an opaque shape.
//! Antialiased edges and partially transparent pixels still go through over().
use super::super::{LINEAR_RGB_TO_SRGB_TABLE, SRGB_TO_LINEAR_RGB_TABLE};
use super::{Palette, RGBA8};
use std::arch::x86_64::*;

// The 8-bit sRGB round trip preserves all values above 127. Differences
// below 128 fit in signed nibbles. Pack pairs of lookup tables into one
// 16-byte table for a byte shuffle. Check both conditions at compile time.
const CORRECTIONS: [[u8; 16]; 4] = {
    let mut out = [[0; 16]; 4];
    let mut i = 0;
    while i < 256 {
        let linear = SRGB_TO_LINEAR_RGB_TABLE[i];
        let back = LINEAR_RGB_TO_SRGB_TABLE[linear as usize];
        let delta = back as i16 - i as i16;
        if i < 128 {
            assert!(delta >= -8 && delta <= 7);
            out[i >> 5][i & 15] |= (delta as u8 & 15) << ((i & 16) >> 2);
        } else {
            assert!(delta == 0);
        }
        i += 1;
    }
    out
};

#[inline]
#[target_feature(enable = "avx2")]
fn round_trip(color: __m256i) -> __m256i {
    // Bit 7 zeroes the result of a byte shuffle, i.e. no correction.
    // Bits 6 and 5 select a table, and bit 4 selects its high nibble.
    let [a, b, c, d] = CORRECTIONS
        .map(|t| _mm256_shuffle_epi8(_mm256_broadcastsi128_si256(bytemuck::cast(t)), color));
    let bit5 = _mm256_slli_epi16::<2>(color);
    let low = _mm256_blendv_epi8(a, b, bit5);
    let high = _mm256_blendv_epi8(c, d, bit5);
    let both = _mm256_blendv_epi8(low, high, _mm256_slli_epi16::<1>(color));
    let delta = _mm256_blendv_epi8(
        both,
        _mm256_srli_epi16::<4>(both),
        _mm256_slli_epi16::<3>(color),
    );
    // Sign extend the low four bits.
    let sign = _mm256_set1_epi8(8);
    let delta = _mm256_sub_epi8(
        _mm256_xor_si256(_mm256_and_si256(delta, _mm256_set1_epi8(15)), sign),
        sign,
    );
    _mm256_add_epi8(color, delta)
}

#[target_feature(enable = "avx2")]
pub(super) fn row(
    pixels: &mut [RGBA8],
    mask: &[u8],
    background: &Palette,
    linear: bool,
    over: &impl Fn(&mut RGBA8, u8),
) {
    let (blocks, tail) = pixels.as_chunks_mut::<8>();
    let (alphas, rest) = mask.split_at(blocks.len() * 8);
    for (dst, a) in blocks.iter_mut().zip(alphas.as_chunks::<8>().0) {
        let v = bytemuck::cast(*dst);
        let full = _mm256_cmpeq_epi8(v, _mm256_set1_epi8(-1));
        if (_mm256_movemask_epi8(full) as u32 & 0x8888_8888) == 0x8888_8888 {
            if linear {
                *dst = bytemuck::cast(round_trip(v));
            }
        } else if _mm256_testz_si256(v, v) != 0 {
            if *a == [0; 8] {
                *dst = [background[0]; 8];
            } else {
                *dst = a.map(|v| background[v as usize]);
            }
        } else {
            for (p, &coverage) in dst.iter_mut().zip(a) {
                over(p, coverage);
            }
        }
    }
    for (p, &a) in tail.iter_mut().zip(rest) {
        over(p, a);
    }
}

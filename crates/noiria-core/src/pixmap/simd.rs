//! x86_64 AVX2/SSE2/SSSE3 pixel kernels for `Pixmap`.
//!
//! メモリ I/O は `crate::x86` の型付きロード/ストア経由なので、カーネル本体はすべて安全な関数。
//! `#[target_feature]` 付きの関数は、呼び出し側が `unsafe` で呼ぶ（AVX2/SSSE3 は `is_x86_feature_detected!`
//! で確認、SSE2 は x86_64 の基準機能）。

use std::arch::x86_64::*;

use super::{
    blit_row_opacity_scalar, blit_row_opaque_scalar, lerp_bytes_scalar, premultiply_rgba_scalar,
    to_bgrx_u32_scalar, universal_lut_scalar,
};
use crate::x86::{load64, load128, load256, store128, store256};

// For 0 <= v <= 65025, ((v + 128) * 257) >> 16 == ((v + 128) + ((v + 128) >> 8)) >> 8 == (v + 127) / 255.
// v + 128 <= 65153 fits in u16 without overflow, so vpmulhuw computes exact div255 in 1 instruction.
#[target_feature(enable = "avx2")]
#[inline]
fn div255_epi16_avx2(v: __m256i, v128: __m256i, v0101: __m256i) -> __m256i {
    _mm256_mulhi_epu16(_mm256_add_epi16(v, v128), v0101)
}

#[target_feature(enable = "sse2")]
#[inline]
fn div255_epi16_sse2(v: __m128i, v128: __m128i, v0101: __m128i) -> __m128i {
    _mm_mulhi_epu16(_mm_add_epi16(v, v128), v0101)
}

/// 各画素の alpha バイトを 16 ビット 4 本へ複製するシャッフルマスク（下位/上位 2 画素ずつ）。
#[target_feature(enable = "avx2")]
#[inline]
fn alpha_shuffles_avx2() -> (__m256i, __m256i) {
    let lo = _mm256_setr_epi8(
        3, -128, 3, -128, 3, -128, 3, -128, 7, -128, 7, -128, 7, -128, 7, -128, 3, -128, 3, -128,
        3, -128, 3, -128, 7, -128, 7, -128, 7, -128, 7, -128,
    );
    let hi = _mm256_setr_epi8(
        11, -128, 11, -128, 11, -128, 11, -128, 15, -128, 15, -128, 15, -128, 15, -128, 11, -128,
        11, -128, 11, -128, 11, -128, 15, -128, 15, -128, 15, -128, 15, -128,
    );
    (lo, hi)
}

#[target_feature(enable = "avx2")]
pub(super) fn to_bgrx_u32_avx2(src: &[u8], out: &mut [u32]) {
    let n = out.len().min(src.len() / 4);
    let (src_chunks, src_rem) = src[..n * 4].as_chunks::<32>();
    let (out_chunks, out_rem) = out[..n].as_chunks_mut::<8>();
    let mask = _mm256_setr_epi8(
        2, 1, 0, -128, 6, 5, 4, -128, 10, 9, 8, -128, 14, 13, 12, -128, 2, 1, 0, -128, 6, 5, 4,
        -128, 10, 9, 8, -128, 14, 13, 12, -128,
    );
    for (s, d) in src_chunks.iter().zip(out_chunks) {
        store256(d, _mm256_shuffle_epi8(load256(s), mask));
    }
    to_bgrx_u32_scalar(src_rem, out_rem);
}

#[target_feature(enable = "ssse3")]
pub(super) fn to_bgrx_u32_ssse3(src: &[u8], out: &mut [u32]) {
    let n = out.len().min(src.len() / 4);
    let (src_chunks, src_rem) = src[..n * 4].as_chunks::<16>();
    let (out_chunks, out_rem) = out[..n].as_chunks_mut::<4>();
    let mask = _mm_setr_epi8(
        2, 1, 0, -128, 6, 5, 4, -128, 10, 9, 8, -128, 14, 13, 12, -128,
    );
    for (s, d) in src_chunks.iter().zip(out_chunks) {
        store128(d, _mm_shuffle_epi8(load128(s), mask));
    }
    to_bgrx_u32_scalar(src_rem, out_rem);
}

#[target_feature(enable = "avx2")]
pub(super) fn lerp_bytes_avx2(out: &mut [u8], a: &[u8], b: &[u8], t256: u32) {
    let len = out.len().min(a.len()).min(b.len());
    let (out_chunks, out_rem) = out[..len].as_chunks_mut::<32>();
    let (a_chunks, a_rem) = a[..len].as_chunks::<32>();
    let (b_chunks, b_rem) = b[..len].as_chunks::<32>();
    let zero = _mm256_setzero_si256();
    let v_t = _mm256_set1_epi16(t256 as i16);
    let v_inv = _mm256_set1_epi16((256 - t256) as i16);
    for ((o, a), b) in out_chunks.iter_mut().zip(a_chunks).zip(b_chunks) {
        let va = load256(a);
        let vb = load256(b);
        let a_lo = _mm256_unpacklo_epi8(va, zero);
        let a_hi = _mm256_unpackhi_epi8(va, zero);
        let b_lo = _mm256_unpacklo_epi8(vb, zero);
        let b_hi = _mm256_unpackhi_epi8(vb, zero);
        let lo = _mm256_srli_epi16::<8>(_mm256_add_epi16(
            _mm256_mullo_epi16(a_lo, v_inv),
            _mm256_mullo_epi16(b_lo, v_t),
        ));
        let hi = _mm256_srli_epi16::<8>(_mm256_add_epi16(
            _mm256_mullo_epi16(a_hi, v_inv),
            _mm256_mullo_epi16(b_hi, v_t),
        ));
        store256(o, _mm256_packus_epi16(lo, hi));
    }
    lerp_bytes_scalar(out_rem, a_rem, b_rem, t256);
}

#[target_feature(enable = "sse2")]
pub(super) fn lerp_bytes_sse2(out: &mut [u8], a: &[u8], b: &[u8], t256: u32) {
    let len = out.len().min(a.len()).min(b.len());
    let (out_chunks, out_rem) = out[..len].as_chunks_mut::<16>();
    let (a_chunks, a_rem) = a[..len].as_chunks::<16>();
    let (b_chunks, b_rem) = b[..len].as_chunks::<16>();
    let zero = _mm_setzero_si128();
    let v_t = _mm_set1_epi16(t256 as i16);
    let v_inv = _mm_set1_epi16((256 - t256) as i16);
    for ((o, a), b) in out_chunks.iter_mut().zip(a_chunks).zip(b_chunks) {
        let va = load128(a);
        let vb = load128(b);
        let a_lo = _mm_unpacklo_epi8(va, zero);
        let a_hi = _mm_unpackhi_epi8(va, zero);
        let b_lo = _mm_unpacklo_epi8(vb, zero);
        let b_hi = _mm_unpackhi_epi8(vb, zero);
        let lo = _mm_srli_epi16::<8>(_mm_add_epi16(
            _mm_mullo_epi16(a_lo, v_inv),
            _mm_mullo_epi16(b_lo, v_t),
        ));
        let hi = _mm_srli_epi16::<8>(_mm_add_epi16(
            _mm_mullo_epi16(a_hi, v_inv),
            _mm_mullo_epi16(b_hi, v_t),
        ));
        store128(o, _mm_packus_epi16(lo, hi));
    }
    lerp_bytes_scalar(out_rem, a_rem, b_rem, t256);
}

/// 8 画素ぶんのプリマルチプライ。alpha が全て 255 なら入力そのまま、全て 0 なら 0 を返す。
#[target_feature(enable = "avx2")]
#[inline]
fn premultiply_block_avx2(vs: __m256i) -> __m256i {
    let alpha_mask = _mm256_set1_epi32(0xFF00_0000u32 as i32);
    if _mm256_testc_si256(vs, alpha_mask) != 0 {
        return vs;
    }
    if _mm256_testz_si256(vs, alpha_mask) != 0 {
        return _mm256_setzero_si256();
    }
    let zero = _mm256_setzero_si256();
    let v128 = _mm256_set1_epi16(128);
    let v0101 = _mm256_set1_epi16(0x0101);
    let (shuf_lo, shuf_hi) = alpha_shuffles_avx2();
    let a_lo = _mm256_shuffle_epi8(vs, shuf_lo);
    let a_hi = _mm256_shuffle_epi8(vs, shuf_hi);
    let s_lo = _mm256_unpacklo_epi8(vs, zero);
    let s_hi = _mm256_unpackhi_epi8(vs, zero);
    let p_lo = div255_epi16_avx2(_mm256_mullo_epi16(s_lo, a_lo), v128, v0101);
    let p_hi = div255_epi16_avx2(_mm256_mullo_epi16(s_hi, a_hi), v128, v0101);
    let premul = _mm256_packus_epi16(p_lo, p_hi);
    _mm256_or_si256(
        _mm256_andnot_si256(alpha_mask, premul),
        _mm256_and_si256(alpha_mask, vs),
    )
}

/// `src` を（straight alpha → premultiplied として）`dst` へ書く。
#[target_feature(enable = "avx2")]
pub(super) fn premultiply_rgba_avx2(src: &[u8], dst: &mut [u8]) {
    let len = src.len().min(dst.len()) & !3;
    let (src_chunks, src_rem) = src[..len].as_chunks::<32>();
    let (dst_chunks, dst_rem) = dst[..len].as_chunks_mut::<32>();
    for (s, d) in src_chunks.iter().zip(dst_chunks) {
        store256(d, premultiply_block_avx2(load256(s)));
    }
    premultiply_rgba_scalar(src_rem, dst_rem);
}

/// `buf` をその場でプリマルチプライする。全不透明のブロックは書き戻さない。
#[target_feature(enable = "avx2")]
pub(super) fn premultiply_rgba_in_place_avx2(buf: &mut [u8]) {
    let len = buf.len() & !3;
    let alpha_mask = _mm256_set1_epi32(0xFF00_0000u32 as i32);
    let (chunks, rem) = buf[..len].as_chunks_mut::<32>();
    for c in chunks {
        let vs = load256(c);
        if _mm256_testc_si256(vs, alpha_mask) == 0 {
            store256(c, premultiply_block_avx2(vs));
        }
    }
    super::premultiply_rgba_in_place_scalar(rem);
}

/// `src` を `dst` へプリマルチプライして書く（SSE2）。
#[target_feature(enable = "sse2")]
pub(super) fn premultiply_rgba_sse2(src: &[u8], dst: &mut [u8]) {
    let len = src.len().min(dst.len()) & !3;
    let (src_chunks, src_rem) = src[..len].as_chunks::<16>();
    let (dst_chunks, dst_rem) = dst[..len].as_chunks_mut::<16>();
    for (s, d) in src_chunks.iter().zip(dst_chunks) {
        store128(d, premultiply_block_sse2(load128(s)));
    }
    premultiply_rgba_scalar(src_rem, dst_rem);
}

/// `buf` をその場でプリマルチプライする（SSE2）。
#[target_feature(enable = "sse2")]
pub(super) fn premultiply_rgba_in_place_sse2(buf: &mut [u8]) {
    let len = buf.len() & !3;
    let (chunks, rem) = buf[..len].as_chunks_mut::<16>();
    for c in chunks {
        store128(c, premultiply_block_sse2(load128(c)));
    }
    super::premultiply_rgba_in_place_scalar(rem);
}

/// 4 画素ぶんのプリマルチプライ（SSE2）。
#[target_feature(enable = "sse2")]
#[inline]
fn premultiply_block_sse2(vs: __m128i) -> __m128i {
    let zero = _mm_setzero_si128();
    let v128 = _mm_set1_epi16(128);
    let v0101 = _mm_set1_epi16(0x0101);
    let alpha_mask = _mm_set1_epi32(0xFF00_0000u32 as i32);
    let s_lo = _mm_unpacklo_epi8(vs, zero);
    let s_hi = _mm_unpackhi_epi8(vs, zero);
    let a_lo = _mm_shufflehi_epi16::<0xFF>(_mm_shufflelo_epi16::<0xFF>(s_lo));
    let a_hi = _mm_shufflehi_epi16::<0xFF>(_mm_shufflelo_epi16::<0xFF>(s_hi));
    let p_lo = div255_epi16_sse2(_mm_mullo_epi16(s_lo, a_lo), v128, v0101);
    let p_hi = div255_epi16_sse2(_mm_mullo_epi16(s_hi, a_hi), v128, v0101);
    let premul = _mm_packus_epi16(p_lo, p_hi);
    _mm_or_si128(
        _mm_andnot_si128(alpha_mask, premul),
        _mm_and_si128(alpha_mask, vs),
    )
}

#[derive(Clone, Copy)]
pub(super) struct BlitRect {
    pub(super) d_base: usize,
    pub(super) dst_stride: usize,
    pub(super) s_base: usize,
    pub(super) src_stride: usize,
    pub(super) row_bytes: usize,
    pub(super) rows: usize,
    pub(super) opacity: u32,
}

#[target_feature(enable = "avx2")]
pub(super) fn blit_rect_avx2(dst: &mut [u8], src: &[u8], rect: BlitRect) {
    for r in 0..rect.rows {
        let d0 = rect.d_base + r * rect.dst_stride;
        let s0 = rect.s_base + r * rect.src_stride;
        if rect.opacity == 255 {
            blit_row_opaque_avx2(
                &mut dst[d0..d0 + rect.row_bytes],
                &src[s0..s0 + rect.row_bytes],
            );
        } else {
            blit_row_opacity_avx2(
                &mut dst[d0..d0 + rect.row_bytes],
                &src[s0..s0 + rect.row_bytes],
                rect.opacity,
            );
        }
    }
}

#[target_feature(enable = "avx2")]
#[inline]
pub(super) fn blit_row_opaque_avx2(dst_row: &mut [u8], src_row: &[u8]) {
    let len = dst_row.len().min(src_row.len()) & !3;
    let (dst_chunks, dst_rem) = dst_row[..len].as_chunks_mut::<32>();
    let (src_chunks, src_rem) = src_row[..len].as_chunks::<32>();
    let zero = _mm256_setzero_si256();
    let v_ff = _mm256_set1_epi8(-1);
    let alpha_mask = _mm256_set1_epi32(0xFF00_0000u32 as i32);
    let v128 = _mm256_set1_epi16(128);
    let v0101 = _mm256_set1_epi16(0x0101);
    let (shuf_lo, shuf_hi) = alpha_shuffles_avx2();
    for (d, s) in dst_chunks.iter_mut().zip(src_chunks) {
        let vs = load256(s);
        if _mm256_testz_si256(vs, vs) != 0 {
            continue;
        }
        if _mm256_testc_si256(vs, alpha_mask) != 0 {
            store256(d, vs);
            continue;
        }
        let vd = load256(d);
        let v_inv = _mm256_xor_si256(vs, v_ff);
        let inv_lo = _mm256_shuffle_epi8(v_inv, shuf_lo);
        let inv_hi = _mm256_shuffle_epi8(v_inv, shuf_hi);
        let d_lo = _mm256_unpacklo_epi8(vd, zero);
        let d_hi = _mm256_unpackhi_epi8(vd, zero);
        let s_lo = div255_epi16_avx2(_mm256_mullo_epi16(d_lo, inv_lo), v128, v0101);
        let s_hi = div255_epi16_avx2(_mm256_mullo_epi16(d_hi, inv_hi), v128, v0101);
        let scaled = _mm256_packus_epi16(s_lo, s_hi);
        store256(d, _mm256_adds_epu8(vs, scaled));
    }
    blit_row_opaque_scalar(dst_rem, src_rem);
}

#[target_feature(enable = "avx2")]
#[inline]
pub(super) fn blit_row_opacity_avx2(dst_row: &mut [u8], src_row: &[u8], o: u32) {
    let len = dst_row.len().min(src_row.len()) & !3;
    let (dst_chunks, dst_rem) = dst_row[..len].as_chunks_mut::<32>();
    let (src_chunks, src_rem) = src_row[..len].as_chunks::<32>();
    let zero = _mm256_setzero_si256();
    let v_ff = _mm256_set1_epi8(-1);
    let v_o = _mm256_set1_epi16(o as i16);
    let v128 = _mm256_set1_epi16(128);
    let v0101 = _mm256_set1_epi16(0x0101);
    let (shuf_lo, shuf_hi) = alpha_shuffles_avx2();
    for (d, s) in dst_chunks.iter_mut().zip(src_chunks) {
        let vs = load256(s);
        if _mm256_testz_si256(vs, vs) != 0 {
            continue;
        }
        let sc_lo = div255_epi16_avx2(
            _mm256_mullo_epi16(_mm256_unpacklo_epi8(vs, zero), v_o),
            v128,
            v0101,
        );
        let sc_hi = div255_epi16_avx2(
            _mm256_mullo_epi16(_mm256_unpackhi_epi8(vs, zero), v_o),
            v128,
            v0101,
        );
        let vsc = _mm256_packus_epi16(sc_lo, sc_hi);
        let vd = load256(d);
        let v_inv = _mm256_xor_si256(vsc, v_ff);
        let inv_lo = _mm256_shuffle_epi8(v_inv, shuf_lo);
        let inv_hi = _mm256_shuffle_epi8(v_inv, shuf_hi);
        let d_lo = _mm256_unpacklo_epi8(vd, zero);
        let d_hi = _mm256_unpackhi_epi8(vd, zero);
        let s_lo = div255_epi16_avx2(_mm256_mullo_epi16(d_lo, inv_lo), v128, v0101);
        let s_hi = div255_epi16_avx2(_mm256_mullo_epi16(d_hi, inv_hi), v128, v0101);
        let scaled = _mm256_packus_epi16(s_lo, s_hi);
        store256(d, _mm256_adds_epu8(vsc, scaled));
    }
    blit_row_opacity_scalar(dst_rem, src_rem, o);
}

#[target_feature(enable = "sse2")]
pub(super) fn blit_rect_sse2(dst: &mut [u8], src: &[u8], rect: BlitRect) {
    for r in 0..rect.rows {
        let d0 = rect.d_base + r * rect.dst_stride;
        let s0 = rect.s_base + r * rect.src_stride;
        if rect.opacity == 255 {
            blit_row_opaque_sse2(
                &mut dst[d0..d0 + rect.row_bytes],
                &src[s0..s0 + rect.row_bytes],
            );
        } else {
            blit_row_opacity_sse2(
                &mut dst[d0..d0 + rect.row_bytes],
                &src[s0..s0 + rect.row_bytes],
                rect.opacity,
            );
        }
    }
}

#[target_feature(enable = "sse2")]
#[inline]
pub(super) fn blit_row_opaque_sse2(dst_row: &mut [u8], src_row: &[u8]) {
    let len = dst_row.len().min(src_row.len()) & !3;
    let (dst_chunks, dst_rem) = dst_row[..len].as_chunks_mut::<16>();
    let (src_chunks, src_rem) = src_row[..len].as_chunks::<16>();
    let zero = _mm_setzero_si128();
    let v_ff = _mm_set1_epi8(-1);
    let v255 = _mm_set1_epi16(255);
    let v128 = _mm_set1_epi16(128);
    let v0101 = _mm_set1_epi16(0x0101);
    for (d, s) in dst_chunks.iter_mut().zip(src_chunks) {
        let vs = load128(s);
        if _mm_movemask_epi8(_mm_cmpeq_epi8(vs, zero)) == 0xFFFF {
            continue;
        }
        if (_mm_movemask_epi8(_mm_cmpeq_epi8(vs, v_ff)) & 0x8888) == 0x8888 {
            store128(d, vs);
            continue;
        }
        let vd = load128(d);
        let s_lo = _mm_unpacklo_epi8(vs, zero);
        let s_hi = _mm_unpackhi_epi8(vs, zero);
        let inv_lo = _mm_sub_epi16(
            v255,
            _mm_shufflehi_epi16::<0xFF>(_mm_shufflelo_epi16::<0xFF>(s_lo)),
        );
        let inv_hi = _mm_sub_epi16(
            v255,
            _mm_shufflehi_epi16::<0xFF>(_mm_shufflelo_epi16::<0xFF>(s_hi)),
        );
        let d_lo = _mm_unpacklo_epi8(vd, zero);
        let d_hi = _mm_unpackhi_epi8(vd, zero);
        let sc_lo = div255_epi16_sse2(_mm_mullo_epi16(d_lo, inv_lo), v128, v0101);
        let sc_hi = div255_epi16_sse2(_mm_mullo_epi16(d_hi, inv_hi), v128, v0101);
        let scaled = _mm_packus_epi16(sc_lo, sc_hi);
        store128(d, _mm_adds_epu8(vs, scaled));
    }
    blit_row_opaque_scalar(dst_rem, src_rem);
}

#[target_feature(enable = "sse2")]
#[inline]
pub(super) fn blit_row_opacity_sse2(dst_row: &mut [u8], src_row: &[u8], o: u32) {
    let len = dst_row.len().min(src_row.len()) & !3;
    let (dst_chunks, dst_rem) = dst_row[..len].as_chunks_mut::<16>();
    let (src_chunks, src_rem) = src_row[..len].as_chunks::<16>();
    let zero = _mm_setzero_si128();
    let v_o = _mm_set1_epi16(o as i16);
    let v255 = _mm_set1_epi16(255);
    let v128 = _mm_set1_epi16(128);
    let v0101 = _mm_set1_epi16(0x0101);
    for (d, s) in dst_chunks.iter_mut().zip(src_chunks) {
        let vs = load128(s);
        if _mm_movemask_epi8(_mm_cmpeq_epi8(vs, zero)) == 0xFFFF {
            continue;
        }
        let sc_lo = div255_epi16_sse2(
            _mm_mullo_epi16(_mm_unpacklo_epi8(vs, zero), v_o),
            v128,
            v0101,
        );
        let sc_hi = div255_epi16_sse2(
            _mm_mullo_epi16(_mm_unpackhi_epi8(vs, zero), v_o),
            v128,
            v0101,
        );
        let vsc = _mm_packus_epi16(sc_lo, sc_hi);
        let inv_lo = _mm_sub_epi16(
            v255,
            _mm_shufflehi_epi16::<0xFF>(_mm_shufflelo_epi16::<0xFF>(sc_lo)),
        );
        let inv_hi = _mm_sub_epi16(
            v255,
            _mm_shufflehi_epi16::<0xFF>(_mm_shufflelo_epi16::<0xFF>(sc_hi)),
        );
        let vd = load128(d);
        let d_lo = _mm_unpacklo_epi8(vd, zero);
        let d_hi = _mm_unpackhi_epi8(vd, zero);
        let bd_lo = div255_epi16_sse2(_mm_mullo_epi16(d_lo, inv_lo), v128, v0101);
        let bd_hi = div255_epi16_sse2(_mm_mullo_epi16(d_hi, inv_hi), v128, v0101);
        let scaled = _mm_packus_epi16(bd_lo, bd_hi);
        store128(d, _mm_adds_epu8(vsc, scaled));
    }
    blit_row_opacity_scalar(dst_rem, src_rem, o);
}

#[target_feature(enable = "avx2")]
pub(super) fn universal_avx2(out: &mut [u8], a: &[u8], b: &[u8], rule: &[u8], lut: &[u16; 256]) {
    let pixels = rule
        .len()
        .min(out.len() / 4)
        .min(a.len() / 4)
        .min(b.len() / 4);
    let (out_chunks, out_rem) = out[..pixels * 4].as_chunks_mut::<32>();
    let (a_chunks, a_rem) = a[..pixels * 4].as_chunks::<32>();
    let (b_chunks, b_rem) = b[..pixels * 4].as_chunks::<32>();
    let (rule_chunks, rule_rem) = rule[..pixels].as_chunks::<8>();
    let zero = _mm256_setzero_si256();
    let v256 = _mm256_set1_epi16(256);

    // lut は r に関して単調非増加:
    // r <= max_b_rule なら lut[r] == 256 (純粋に b)、r >= min_a_rule なら lut[r] == 0 (純粋に a)。
    let max_b_rule = lut.iter().rposition(|&v| v == 256);
    let min_a_rule = lut.iter().position(|&v| v == 0);
    let v_max_b = max_b_rule.map(|v| _mm_set1_epi8(v as i8));
    let v_min_a = min_a_rule.map(|v| _mm_set1_epi8(v as i8));

    // 4 本の iterator を zip すると誘導変数が増えてレジスタが溢れ、ループ不変の分岐条件までスタックに
    // 退避される（実測で 5〜10% 遅い）。添字 1 本で回し、rule の索引は境界検査なしで読む。
    let n = out_chunks.len();
    let (a_chunks, b_chunks, rule_chunks) = (&a_chunks[..n], &b_chunks[..n], &rule_chunks[..n]);
    let rule_bytes = &rule[..n * 8];
    for i in 0..n {
        let (o, a, b, r) = (
            &mut out_chunks[i],
            &a_chunks[i],
            &b_chunks[i],
            &rule_chunks[i],
        );
        let vr = load64(r);
        if let Some(vb_thr) = v_max_b
            && (_mm_movemask_epi8(_mm_cmpeq_epi8(_mm_max_epu8(vr, vb_thr), vb_thr)) & 0xFF) == 0xFF
        {
            store256(o, load256(b));
            continue;
        }
        if let Some(va_thr) = v_min_a
            && (_mm_movemask_epi8(_mm_cmpeq_epi8(_mm_min_epu8(vr, va_thr), va_thr)) & 0xFF) == 0xFF
        {
            store256(o, load256(a));
            continue;
        }
        let va = load256(a);
        let vb = load256(b);
        let rep = |k: usize| {
            // SAFETY: `i < n`、`k < 8`、`rule_bytes.len() == n * 8` なので `i * 8 + k < rule_bytes.len()`。
            let r = unsafe { *rule_bytes.get_unchecked(i * 8 + k) };
            (lut[r as usize] as i64).wrapping_mul(0x0001_0001_0001_0001)
        };
        let t_lo = _mm256_setr_epi64x(rep(0), rep(1), rep(4), rep(5));
        let t_hi = _mm256_setr_epi64x(rep(2), rep(3), rep(6), rep(7));
        let inv_lo = _mm256_sub_epi16(v256, t_lo);
        let inv_hi = _mm256_sub_epi16(v256, t_hi);
        let a_lo = _mm256_unpacklo_epi8(va, zero);
        let a_hi = _mm256_unpackhi_epi8(va, zero);
        let b_lo = _mm256_unpacklo_epi8(vb, zero);
        let b_hi = _mm256_unpackhi_epi8(vb, zero);
        let lo = _mm256_srli_epi16::<8>(_mm256_add_epi16(
            _mm256_mullo_epi16(a_lo, inv_lo),
            _mm256_mullo_epi16(b_lo, t_lo),
        ));
        let hi = _mm256_srli_epi16::<8>(_mm256_add_epi16(
            _mm256_mullo_epi16(a_hi, inv_hi),
            _mm256_mullo_epi16(b_hi, t_hi),
        ));
        store256(o, _mm256_packus_epi16(lo, hi));
    }
    universal_lut_scalar(out_rem, a_rem, b_rem, rule_rem, lut);
}

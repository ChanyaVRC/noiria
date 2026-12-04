//! x86_64 SIMD の型付きロード/ストア。
//!
//! 引数を `&[T; N]`（ちょうど 128/256 ビット）に限ることで、範囲外アクセスを型で排除する。
//! これにより `pixmap::simd` と `scale` のカーネルは、生ポインタ演算なしの安全な関数になる。
//! `loadu`/`storeu` はアラインを要求しない。

use std::arch::x86_64::*;

/// 1 要素に padding も未初期化バイトも持たない整数レーン。
pub(crate) trait Lane: Copy {}
impl Lane for u8 {}
impl Lane for u16 {}
impl Lane for u32 {}

#[inline]
#[target_feature(enable = "avx")]
pub(crate) fn load256<T: Lane, const N: usize>(src: &[T; N]) -> __m256i {
    const { assert!(size_of::<[T; N]>() == 32) };
    // SAFETY: `src` は 32 バイトの有効な参照（上の const で検査済み）。loadu はアラインを要求しない。
    unsafe { _mm256_loadu_si256(src.as_ptr().cast()) }
}

#[inline]
#[target_feature(enable = "avx")]
pub(crate) fn store256<T: Lane, const N: usize>(dst: &mut [T; N], v: __m256i) {
    const { assert!(size_of::<[T; N]>() == 32) };
    // SAFETY: `dst` は 32 バイトの有効な排他参照（上の const で検査済み）。storeu はアラインを要求しない。
    unsafe { _mm256_storeu_si256(dst.as_mut_ptr().cast(), v) }
}

#[inline]
#[target_feature(enable = "sse2")]
pub(crate) fn load128<T: Lane, const N: usize>(src: &[T; N]) -> __m128i {
    const { assert!(size_of::<[T; N]>() == 16) };
    // SAFETY: `src` は 16 バイトの有効な参照。loadu はアラインを要求しない。
    unsafe { _mm_loadu_si128(src.as_ptr().cast()) }
}

#[inline]
#[target_feature(enable = "sse2")]
pub(crate) fn store128<T: Lane, const N: usize>(dst: &mut [T; N], v: __m128i) {
    const { assert!(size_of::<[T; N]>() == 16) };
    // SAFETY: `dst` は 16 バイトの有効な排他参照。storeu はアラインを要求しない。
    unsafe { _mm_storeu_si128(dst.as_mut_ptr().cast(), v) }
}

/// 下位 64 ビットだけを埋める（上位は 0）。
#[inline]
#[target_feature(enable = "sse2")]
pub(crate) fn load64(src: &[u8; 8]) -> __m128i {
    // SAFETY: `src` は 8 バイトの有効な参照。loadl_epi64 はアラインを要求しない。
    unsafe { _mm_loadl_epi64(src.as_ptr().cast()) }
}

#[inline]
#[target_feature(enable = "avx")]
pub(crate) fn load256_f32(src: &[f32; 8]) -> __m256 {
    // SAFETY: `src` は 32 バイトの有効な参照。loadu はアラインを要求しない。
    unsafe { _mm256_loadu_ps(src.as_ptr()) }
}

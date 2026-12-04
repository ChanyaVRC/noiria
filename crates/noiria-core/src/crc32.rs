//! CRC-32 (ITU-T V.42 / zlib / PNG。反転多項式 0xEDB88320)。
//!
//! PNG チャンクと pak エントリ（平文）の整合性検査が共用する。Ogg の CRC32
//! (`codec/ogg.rs`) は多項式・反射方向が異なる別物なので共用しない。
//!
//! x86_64 で PCLMULQDQ + SSE4.1 が使えれば 64 バイト単位の fold-by-4 キャリーレス乗算
//! （Intel "Fast CRC Computation for Generic Polynomials Using PCLMULQDQ"）で処理し、
//! 端数と非対応 CPU は slice-by-4 テーブルで処理する。どちらも同じ値を返す。

/// `data` の CRC-32。
pub fn crc32(data: &[u8]) -> u32 {
    crc32_update(0, data)
}

/// `crc`（直前までのデータの CRC-32。最初は 0）に `data` を続けた CRC-32。
/// `crc32_update(crc32(a), b) == crc32(a ++ b)`。
pub fn crc32_update(crc: u32, data: &[u8]) -> u32 {
    !update_reg(!crc, data)
}

fn update_reg(reg: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    if data.len() >= pclmul::MIN_LEN
        && is_x86_feature_detected!("pclmulqdq")
        && is_x86_feature_detected!("sse4.1")
    {
        // SAFETY: PCLMULQDQ と SSE4.1 の有無を直前で確認した。
        return unsafe { pclmul::update_reg(reg, data) };
    }
    update_reg_scalar(reg, data)
}

/// slice-by-4 用テーブル。
const TABLES: [[u32; 256]; 4] = {
    let mut t = [[0u32; 256]; 4];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0xEDB8_8320
            } else {
                c >> 1
            };
            k += 1;
        }
        t[0][i] = c;
        i += 1;
    }
    let mut j = 1usize;
    while j < 4 {
        let mut i = 0usize;
        while i < 256 {
            let prev = t[j - 1][i];
            t[j][i] = (prev >> 8) ^ t[0][(prev & 0xFF) as usize];
            i += 1;
        }
        j += 1;
    }
    t
};

/// 反転前のレジスタ値 `reg` に `data` を流し込む（初期値・最終 XOR は呼び出し側）。
fn update_reg_scalar(mut reg: u32, data: &[u8]) -> u32 {
    let (chunks, rem) = data.as_chunks::<4>();
    for &b in chunks {
        reg ^= u32::from_le_bytes(b);
        reg = TABLES[3][(reg & 0xFF) as usize]
            ^ TABLES[2][((reg >> 8) & 0xFF) as usize]
            ^ TABLES[1][((reg >> 16) & 0xFF) as usize]
            ^ TABLES[0][(reg >> 24) as usize];
    }
    for &byte in rem {
        reg = (reg >> 8) ^ TABLES[0][((reg ^ byte as u32) & 0xFF) as usize];
    }
    reg
}

#[cfg(target_arch = "x86_64")]
mod pclmul {
    use std::arch::x86_64::*;

    use crate::x86::load128;

    /// fold-by-4 は 4 ブロック (64 バイト) を初期値に取るので、それ未満は slice-by-4 に任せる。
    pub(super) const MIN_LEN: usize = 64;

    // x^n mod P（ビット反転表現）。fold 距離 512/128 ビットと 64→32 ビット縮約、Barrett 定数。
    const K1: i64 = 0x1_5444_2bd4;
    const K2: i64 = 0x1_c6e4_1596;
    const K3: i64 = 0x1_7519_97d0;
    const K4: i64 = 0x0_ccaa_009e;
    const K5: i64 = 0x1_63cd_6124;
    const P_X: i64 = 0x1_DB71_0641;
    const U_PRIME: i64 = 0x1_F701_1641;

    #[inline]
    #[target_feature(enable = "pclmulqdq,sse4.1")]
    fn fold(acc: __m128i, next: __m128i, keys: __m128i) -> __m128i {
        let lo = _mm_clmulepi64_si128::<0x00>(acc, keys);
        let hi = _mm_clmulepi64_si128::<0x11>(acc, keys);
        _mm_xor_si128(_mm_xor_si128(next, lo), hi)
    }

    #[target_feature(enable = "pclmulqdq,sse4.1")]
    pub(super) fn update_reg(reg: u32, data: &[u8]) -> u32 {
        let (blocks, rest) = data.as_chunks::<16>();
        if blocks.len() < 4 {
            return super::update_reg_scalar(reg, data);
        }
        let mut x3 = _mm_xor_si128(load128(&blocks[0]), _mm_cvtsi32_si128(reg as i32));
        let mut x2 = load128(&blocks[1]);
        let mut x1 = load128(&blocks[2]);
        let mut x0 = load128(&blocks[3]);
        let k1k2 = _mm_set_epi64x(K2, K1);
        let (quads, tail) = blocks[4..].as_chunks::<4>();
        for q in quads {
            x3 = fold(x3, load128(&q[0]), k1k2);
            x2 = fold(x2, load128(&q[1]), k1k2);
            x1 = fold(x1, load128(&q[2]), k1k2);
            x0 = fold(x0, load128(&q[3]), k1k2);
        }
        let k3k4 = _mm_set_epi64x(K4, K3);
        let mut x = fold(x3, x2, k3k4);
        x = fold(x, x1, k3k4);
        x = fold(x, x0, k3k4);
        for b in tail {
            x = fold(x, load128(b), k3k4);
        }

        // 128 → 64 → 32 ビットへ縮約し、Barrett 還元でレジスタ値を得る。
        let low32 = _mm_set_epi32(0, 0, 0, !0);
        let x = _mm_xor_si128(
            _mm_clmulepi64_si128::<0x10>(x, k3k4),
            _mm_srli_si128::<8>(x),
        );
        let x = _mm_xor_si128(
            _mm_clmulepi64_si128::<0x00>(_mm_and_si128(x, low32), _mm_set_epi64x(0, K5)),
            _mm_srli_si128::<4>(x),
        );
        let pu = _mm_set_epi64x(U_PRIME, P_X);
        let t1 = _mm_clmulepi64_si128::<0x10>(_mm_and_si128(x, low32), pu);
        let t2 = _mm_clmulepi64_si128::<0x00>(_mm_and_si128(t1, low32), pu);
        let reg = _mm_extract_epi32::<1>(_mm_xor_si128(x, t2)) as u32;
        super::update_reg_scalar(reg, rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bitwise_reference(data: &[u8]) -> u32 {
        let mut c = !0u32;
        for &b in data {
            c ^= b as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    (c >> 1) ^ 0xEDB8_8320
                } else {
                    c >> 1
                };
            }
        }
        !c
    }

    fn scalar_crc32(data: &[u8]) -> u32 {
        !update_reg_scalar(!0, data)
    }

    fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        let mut s = seed;
        (0..len)
            .map(|_| {
                s = s
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (s >> 33) as u8
            })
            .collect()
    }

    #[test]
    fn known_vectors() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(
            crc32(b"The quick brown fox jumps over the lazy dog"),
            0x414F_A339
        );
        assert_eq!(crc32(&[0u8; 4096]), bitwise_reference(&[0u8; 4096]));
    }

    #[test]
    fn dispatched_matches_scalar_and_bitwise_reference_for_all_small_lengths() {
        let data = pseudo_random(300, 1);
        for len in 0..=256 {
            let d = &data[..len];
            assert_eq!(crc32(d), scalar_crc32(d), "len={len}");
            assert_eq!(crc32(d), bitwise_reference(d), "len={len}");
        }
    }

    #[test]
    fn unaligned_slices_and_large_buffers_match_scalar() {
        let data = pseudo_random((1 << 20) + 37, 2);
        for start in 0..16 {
            for len in [63usize, 64, 65, 127, 128, 129, 1000, 4097, 65537] {
                let d = &data[start..start + len];
                assert_eq!(crc32(d), scalar_crc32(d), "start={start} len={len}");
            }
        }
        assert_eq!(crc32(&data), scalar_crc32(&data));
        assert_eq!(crc32(&data[3..]), scalar_crc32(&data[3..]));
    }

    #[test]
    fn incremental_updates_match_one_shot() {
        let data = pseudo_random(1 << 20, 3);
        let whole = crc32(&data);
        for chunk in [1usize, 7, 63, 64, 65, 1000, 4096, 100_000] {
            let mut crc = 0;
            for part in data.chunks(chunk) {
                crc = crc32_update(crc, part);
            }
            assert_eq!(crc, whole, "chunk={chunk}");
        }
        for split in [0usize, 1, 64, 333, 1 << 19, data.len()] {
            let (a, b) = data.split_at(split);
            assert_eq!(crc32_update(crc32(a), b), whole, "split={split}");
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn pclmul_kernel_matches_scalar_when_available() {
        if !(is_x86_feature_detected!("pclmulqdq") && is_x86_feature_detected!("sse4.1")) {
            return;
        }
        let data = pseudo_random(5000, 4);
        for len in [64usize, 65, 79, 80, 127, 128, 191, 192, 255, 256, 257, 4999] {
            for reg in [!0u32, 0, 0x1234_5678] {
                let d = &data[..len];
                // SAFETY: PCLMULQDQ と SSE4.1 の有無を関数冒頭で確認した。
                let fast = unsafe { pclmul::update_reg(reg, d) };
                assert_eq!(fast, update_reg_scalar(reg, d), "len={len} reg={reg:#x}");
            }
        }
    }
}

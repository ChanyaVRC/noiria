//! AES-256 (FIPS 197) の CTR モード (NIST SP 800-38A)。`pak.rs` の NPK2 暗号化 pak が使う。
//!
//! カウンタブロックは `nonce`(12 バイト) || 32bit ビッグエンディアンのブロックカウンタ
//! （GCM と同じ配置）。カウンタは 2^32 で wrap し、nonce 部へは繰り上げない。
//! XOR ベースなので暗号化と復号は同一演算 (`apply_keystream`) で行える。
//!
//! x86_64 で AES-NI が使えれば 8 ブロック並列で処理し、使えなければ T テーブルの
//! スカラー実装で処理する。出力はビット単位で同一。テーブル参照はキャッシュタイミングで
//! 鍵が漏れうるが、pak の鍵はエンジンバイナリに埋め込む難読化用で、同一マシン上の
//! 攻撃者はバイナリから直接取り出せるため脅威モデル上の差はない。

const ROUNDS: usize = 14;
const RK_WORDS: usize = 4 * (ROUNDS + 1);

const SBOX: [u8; 256] = {
    let mut sbox = [0u8; 256];
    // p は 3 の冪で GF(2^8)* を一巡し、q は常にその逆元（3 で割る）になる。
    let mut p: u8 = 1;
    let mut q: u8 = 1;
    loop {
        p = p ^ (p << 1) ^ if p & 0x80 != 0 { 0x1B } else { 0 };
        q ^= q << 1;
        q ^= q << 2;
        q ^= q << 4;
        if q & 0x80 != 0 {
            q ^= 0x09;
        }
        let affine = q ^ q.rotate_left(1) ^ q.rotate_left(2) ^ q.rotate_left(3) ^ q.rotate_left(4);
        sbox[p as usize] = affine ^ 0x63;
        if p == 1 {
            break;
        }
    }
    sbox[0] = 0x63;
    sbox
};

/// `TE[k][x]` = SubBytes + MixColumns の 1 列分（ビッグエンディアン語）を `8k` ビット右回転したもの。
const TE: [[u32; 256]; 4] = {
    let mut te = [[0u32; 256]; 4];
    let mut i = 0;
    while i < 256 {
        let s = SBOX[i];
        let s2 = (s << 1) ^ if s & 0x80 != 0 { 0x1B } else { 0 };
        let s3 = s2 ^ s;
        let w = u32::from_be_bytes([s2, s, s, s3]);
        te[0][i] = w;
        te[1][i] = w.rotate_right(8);
        te[2][i] = w.rotate_right(16);
        te[3][i] = w.rotate_right(24);
        i += 1;
    }
    te
};

fn sub_word(w: u32) -> u32 {
    let b = w.to_be_bytes();
    u32::from_be_bytes(b.map(|x| SBOX[x as usize]))
}

/// AES-256 の鍵拡張。ラウンド鍵はビッグエンディアン語の列。
fn expand_key(key: &[u8; 32]) -> [u32; RK_WORDS] {
    const RCON: [u32; 7] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40];
    let mut w = [0u32; RK_WORDS];
    for (dst, src) in w.iter_mut().zip(key.as_chunks::<4>().0) {
        *dst = u32::from_be_bytes(*src);
    }
    for i in 8..RK_WORDS {
        let mut t = w[i - 1];
        if i % 8 == 0 {
            t = sub_word(t.rotate_left(8)) ^ (RCON[i / 8 - 1] << 24);
        } else if i % 8 == 4 {
            t = sub_word(t);
        }
        w[i] = w[i - 8] ^ t;
    }
    w
}

fn encrypt_block(rk: &[u32; RK_WORDS], block: &[u8; 16]) -> [u8; 16] {
    let (rk_rows, _) = rk.as_chunks::<4>();
    let mut s = [0u32; 4];
    for ((dst, src), k) in s.iter_mut().zip(block.as_chunks::<4>().0).zip(&rk_rows[0]) {
        *dst = u32::from_be_bytes(*src) ^ k;
    }
    let byte = |w: u32, shift: u32| ((w >> shift) & 0xFF) as usize;
    for k in &rk_rows[1..ROUNDS] {
        let mut t = [0u32; 4];
        for (c, tc) in t.iter_mut().enumerate() {
            *tc = TE[0][byte(s[c], 24)]
                ^ TE[1][byte(s[(c + 1) % 4], 16)]
                ^ TE[2][byte(s[(c + 2) % 4], 8)]
                ^ TE[3][byte(s[(c + 3) % 4], 0)]
                ^ k[c];
        }
        s = t;
    }
    let k = &rk_rows[ROUNDS];
    let mut out = [0u8; 16];
    for (c, dst) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let w = u32::from_be_bytes([
            SBOX[byte(s[c], 24)],
            SBOX[byte(s[(c + 1) % 4], 16)],
            SBOX[byte(s[(c + 2) % 4], 8)],
            SBOX[byte(s[(c + 3) % 4], 0)],
        ]) ^ k[c];
        *dst = w.to_be_bytes();
    }
    out
}

fn counter_block(nonce: &[u8; 12], counter: u32) -> [u8; 16] {
    let mut b = [0u8; 16];
    b[..12].copy_from_slice(nonce);
    b[12..].copy_from_slice(&counter.to_be_bytes());
    b
}

/// 鍵ストリームのバイト位置 `byte_offset` から `data.len()` バイト分を `data` に XOR する。
///
/// `byte_offset` はブロック境界でなくてよく、任意位置からの部分読み（シーク）に使える。
/// 同じ `(key, nonce)` で異なる平文を暗号化してはならない（CTR モード一般の制約）。
pub fn apply_keystream(key: &[u8; 32], nonce: &[u8; 12], byte_offset: u64, data: &mut [u8]) {
    apply_keystream_impl(key, nonce, byte_offset, data, true);
}

/// `allow_simd` が false ならスカラー経路だけを使う（SIMD 経路との差分テスト用）。
fn apply_keystream_impl(
    key: &[u8; 32],
    nonce: &[u8; 12],
    byte_offset: u64,
    data: &mut [u8],
    allow_simd: bool,
) {
    if data.is_empty() {
        return;
    }
    let rk = expand_key(key);
    let mut counter = (byte_offset / 16) as u32;
    let mut pos = 0usize;

    let skip = (byte_offset % 16) as usize;
    if skip != 0 {
        let ks = encrypt_block(&rk, &counter_block(nonce, counter));
        let n = (16 - skip).min(data.len());
        for (d, k) in data[..n].iter_mut().zip(&ks[skip..]) {
            *d ^= k;
        }
        pos = n;
        counter = counter.wrapping_add(1);
    }

    #[cfg(target_arch = "x86_64")]
    if allow_simd && data.len() - pos >= 16 && is_x86_feature_detected!("aes") {
        let (blocks, _) = data[pos..].as_chunks_mut::<16>();
        let n = blocks.len() * 16;
        // SAFETY: AES-NI の有無を直前で確認した。
        counter = unsafe { aesni::xor_blocks(&rk, nonce, counter, blocks) };
        pos += n;
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = allow_simd;

    let (blocks, rest) = data[pos..].as_chunks_mut::<16>();
    for block in blocks {
        let ks = encrypt_block(&rk, &counter_block(nonce, counter));
        for (d, k) in block.iter_mut().zip(&ks) {
            *d ^= k;
        }
        counter = counter.wrapping_add(1);
    }
    if !rest.is_empty() {
        let ks = encrypt_block(&rk, &counter_block(nonce, counter));
        for (d, k) in rest.iter_mut().zip(&ks) {
            *d ^= k;
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod aesni {
    use std::arch::x86_64::*;

    use super::{RK_WORDS, ROUNDS};
    use crate::x86::{load128, store128};

    /// `blocks` へ、カウンタ `counter` から始まる鍵ストリームを XOR する。戻り値は次のカウンタ。
    #[target_feature(enable = "aes")]
    pub(super) fn xor_blocks(
        rk: &[u32; RK_WORDS],
        nonce: &[u8; 12],
        mut counter: u32,
        blocks: &mut [[u8; 16]],
    ) -> u32 {
        // スカラー版の鍵拡張（ビッグエンディアン語）を FIPS 197 のバイト順へ並べ直すと、
        // AES-NI が期待するラウンド鍵そのものになる。
        let mut k = [_mm_setzero_si128(); ROUNDS + 1];
        for (ki, words) in k.iter_mut().zip(rk.as_chunks::<4>().0) {
            let mut bytes = [0u8; 16];
            for (dst, w) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(words) {
                *dst = w.to_be_bytes();
            }
            *ki = load128(&bytes);
        }
        let n: [i32; 3] = std::array::from_fn(|i| {
            i32::from_le_bytes([
                nonce[4 * i],
                nonce[4 * i + 1],
                nonce[4 * i + 2],
                nonce[4 * i + 3],
            ])
        });
        let ctr = |c: u32| _mm_set_epi32(c.swap_bytes() as i32, n[2], n[1], n[0]);

        let (groups, rest) = blocks.as_chunks_mut::<8>();
        for group in groups {
            let mut s = [_mm_setzero_si128(); 8];
            for (i, x) in s.iter_mut().enumerate() {
                *x = _mm_xor_si128(ctr(counter.wrapping_add(i as u32)), k[0]);
            }
            for key in &k[1..ROUNDS] {
                for x in &mut s {
                    *x = _mm_aesenc_si128(*x, *key);
                }
            }
            for (x, block) in s.iter().zip(group.iter_mut()) {
                let ks = _mm_aesenclast_si128(*x, k[ROUNDS]);
                let v = _mm_xor_si128(load128(block), ks);
                store128(block, v);
            }
            counter = counter.wrapping_add(8);
        }
        for block in rest {
            let mut x = _mm_xor_si128(ctr(counter), k[0]);
            for key in &k[1..ROUNDS] {
                x = _mm_aesenc_si128(x, *key);
            }
            let ks = _mm_aesenclast_si128(x, k[ROUNDS]);
            let v = _mm_xor_si128(load128(block), ks);
            store128(block, v);
            counter = counter.wrapping_add(1);
        }
        counter
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn lcg_bytes(len: usize, seed: u64) -> Vec<u8> {
        let mut s = seed;
        (0..len)
            .map(|_| {
                s = s.wrapping_mul(6364136223846793005).wrapping_add(1);
                (s >> 33) as u8
            })
            .collect()
    }

    /// FIPS 197 Appendix C.3 (AES-256)。
    #[test]
    fn fips197_c3_block() {
        let key: [u8; 32] = hex("000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f")
            .try_into()
            .unwrap();
        let pt: [u8; 16] = hex("00112233445566778899aabbccddeeff").try_into().unwrap();
        let ct = encrypt_block(&expand_key(&key), &pt);
        assert_eq!(ct.to_vec(), hex("8ea2b7ca516745bfeafc49904b496089"));
    }

    /// NIST SP 800-38A F.5.5 (CTR-AES256.Encrypt)。初期カウンタブロック
    /// f0..fb || fcfdfeff は nonce = f0..fb、ブロックカウンタ 0xfcfdfeff に相当する。
    #[test]
    fn nist_sp800_38a_f55_ctr_aes256() {
        let key: [u8; 32] = hex("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4")
            .try_into()
            .unwrap();
        let nonce: [u8; 12] = hex("f0f1f2f3f4f5f6f7f8f9fafb").try_into().unwrap();
        let pt = hex(concat!(
            "6bc1bee22e409f96e93d7e117393172a",
            "ae2d8a571e03ac9c9eb76fac45af8e51",
            "30c81c46a35ce411e5fbc1191a0a52ef",
            "f69f2445df4f9b17ad2b417be66c3710",
        ));
        let ct = hex(concat!(
            "601ec313775789a5b7a7f504bbf3d228",
            "f443e3ca4d62b59aca84e990cacaf5c5",
            "2b0930daa23de94ce87017ba2d84988d",
            "dfc9c58db67aada613c2dd08457941a6",
        ));
        let offset = 0xfcfd_feffu64 * 16;
        for simd in [true, false] {
            let mut buf = pt.clone();
            apply_keystream_impl(&key, &nonce, offset, &mut buf, simd);
            assert_eq!(buf, ct, "simd={simd}");
            apply_keystream_impl(&key, &nonce, offset, &mut buf, simd);
            assert_eq!(buf, pt, "simd={simd}");
        }
    }

    #[test]
    fn dispatched_path_matches_scalar_for_edge_lengths_and_offsets() {
        let key: [u8; 32] = lcg_bytes(32, 99).try_into().unwrap();
        let nonce: [u8; 12] = lcg_bytes(12, 77).try_into().unwrap();
        for len in [
            0usize,
            1,
            15,
            16,
            17,
            127,
            128,
            129,
            511,
            512,
            513,
            4097,
            1 << 20,
        ] {
            let src = lcg_bytes(len, 3 + len as u64);
            for offset in [0u64, 1, 15, 16, 100, 127, 128, 4096 + 7] {
                let mut fast = src.clone();
                let mut slow = src.clone();
                apply_keystream(&key, &nonce, offset, &mut fast);
                apply_keystream_impl(&key, &nonce, offset, &mut slow, false);
                assert_eq!(fast, slow, "len={len} offset={offset}");
            }
        }
    }

    #[test]
    fn split_reads_at_arbitrary_offsets_match_single_call() {
        let key = [0x5Au8; 32];
        let nonce = [0xA5u8; 12];
        let data = lcg_bytes(70_000, 11);
        let mut whole = data.clone();
        apply_keystream_impl(&key, &nonce, 0, &mut whole, false);
        for step in [1usize, 7, 15, 16, 17, 127, 128, 129, 4096, 10_007] {
            let mut split = data.clone();
            let mut pos = 0usize;
            while pos < split.len() {
                let end = (pos + step).min(split.len());
                apply_keystream(&key, &nonce, pos as u64, &mut split[pos..end]);
                pos = end;
            }
            assert_eq!(split, whole, "step={step}");
        }
    }

    #[test]
    fn counter_wraparound_matches_scalar() {
        let key = [1u8; 32];
        let nonce = [2u8; 12];
        let offset = (u32::MAX as u64 - 3) * 16 + 5;
        let src = lcg_bytes(1000, 5);
        let mut fast = src.clone();
        let mut slow = src;
        apply_keystream(&key, &nonce, offset, &mut fast);
        apply_keystream_impl(&key, &nonce, offset, &mut slow, false);
        assert_eq!(fast, slow);
    }

    /// `cargo test --release -p noiria-core aes_throughput -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn aes_throughput() {
        let key = [7u8; 32];
        let nonce = [9u8; 12];
        let mut buf = vec![0u8; 16 << 20];
        apply_keystream(&key, &nonce, 0, &mut buf);
        let t = std::time::Instant::now();
        for i in 0..32u64 {
            apply_keystream(&key, &nonce, i, &mut buf);
        }
        let secs = t.elapsed().as_secs_f64();
        eprintln!(
            "AES-256-CTR: {:.2} GB/s",
            32.0 * buf.len() as f64 / secs / 1e9
        );
    }
}

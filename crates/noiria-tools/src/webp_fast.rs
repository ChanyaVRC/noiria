//! 高速デコード向けのサブセット VP8L（WebP ロスレス）エンコーダと near-lossless 前処理。
//!
//! 出力は標準の WebP。変換は subtract-green とタイルごとの予測変換だけで、カラーキャッシュ・
//! メタハフマン・距離 1 以外の後方参照は使わない（デコーダの高速経路だけを通す）。
//! タイルの予測モードは残差の絶対値和（整数）が最小のものを選ぶので、出力は OS や CPU に
//! よらず決定的。`alpha_is_used` は常に 1（0 だと `codec::webp::decode_rgba` が RGB→RGBA を
//! 画素ごとに詰め替えるため遅い）。
//!
//! ビットライタとハフマン符号の構築は image-webp 0.2 の `encoder.rs`（MIT OR Apache-2.0）に基づく。

use std::collections::BinaryHeap;

/// 予測モードの探索範囲。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Effort {
    /// 16px タイル、Left / Top の 2 モード。
    #[default]
    Default,
    /// 32px タイル、VP8L の全 14 モード。
    High,
}

impl Effort {
    fn size_bits(self) -> u32 {
        match self {
            Effort::Default => 4,
            Effort::High => 5,
        }
    }

    fn modes(self) -> &'static [u8] {
        match self {
            Effort::Default => &[1, 2],
            Effort::High => &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13],
        }
    }
}

/// 完全透明画素（`α == 0`）の不可視 RGB を 0 にする。1 画素以上書き換えたら `true`。
pub fn strip_invisible_rgb(rgba: &mut [u8]) -> bool {
    let mut changed = false;
    for px in rgba.as_chunks_mut::<4>().0 {
        if px[3] == 0 && px[..3] != [0, 0, 0] {
            px[..3].fill(0);
            changed = true;
        }
    }
    changed
}

/// near-lossless（grid ±`level`）: 可視画素の RGB を `2*level+1` の倍数へ丸め（誤差 ≤ `level`）、
/// アルファ 0 の画素は RGB を 0 にする。アルファは変えない。`level == 0` は無変更。
pub fn near_lossless_grid_level(rgba: &mut [u8], level: u8) {
    if level == 0 {
        return;
    }
    let step = 2 * u16::from(level) + 1;
    let half = u16::from(level);
    for px in rgba.as_chunks_mut::<4>().0 {
        if px[3] == 0 {
            px[..3].fill(0);
        } else {
            for c in &mut px[..3] {
                *c = ((*c as u16 + half) / step * step).min(255) as u8;
            }
        }
    }
}

/// near-lossless（grid ±1）: 可視画素の RGB を 3 の倍数へ丸め（誤差 ≤ 1）、
/// アルファ 0 の画素は RGB を 0 にする。アルファは変えない。
pub fn near_lossless_grid(rgba: &mut [u8]) {
    near_lossless_grid_level(rgba, 1);
}

/// straight RGBA8 を VP8L WebP へ符号化する。寸法が VP8L の範囲外（0 または 16384 超）や
/// `rgba` の長さが合わない場合は `None`。
pub fn encode(width: u32, height: u32, rgba: &[u8], effort: Effort) -> Option<Vec<u8>> {
    encode_with(width, height, rgba, effort.size_bits(), effort.modes())
}

fn encode_with(
    width: u32,
    height: u32,
    rgba: &[u8],
    size_bits: u32,
    candidates: &[u8],
) -> Option<Vec<u8>> {
    if !(1..=16384).contains(&width)
        || !(1..=16384).contains(&height)
        || rgba.len() != width as usize * height as usize * 4
    {
        return None;
    }
    let (w, h) = (width as usize, height as usize);
    let p: Vec<[u8; 4]> = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .map(|q| [q[0].wrapping_sub(q[1]), q[1], q[2].wrapping_sub(q[1]), q[3]])
        .collect();

    let tile = 1usize << size_bits;
    let (tw, th) = (w.div_ceil(tile), h.div_ceil(tile));
    let residual = |mode: u8, x: usize, y: usize| -> [u8; 4] {
        let i = y * w + x;
        let pred = if x == 0 && y == 0 {
            [0, 0, 0, 255]
        } else if y == 0 {
            p[i - 1]
        } else if x == 0 {
            p[i - w]
        } else {
            // 右端列の TR は仕様上「同じ行の左端」で、行優先の配列ではちょうど i - w + 1 になる。
            predict(mode, p[i - 1], p[i - w], p[i - w + 1], p[i - w - 1])
        };
        std::array::from_fn(|c| p[i][c].wrapping_sub(pred[c]))
    };

    let mut modes = vec![0u8; tw * th];
    for ty in 0..th {
        for tx in 0..tw {
            let cost = |m: u8| -> u64 {
                let mut s = 0u64;
                for y in ty * tile..((ty + 1) * tile).min(h) {
                    for x in tx * tile..((tx + 1) * tile).min(w) {
                        s += residual(m, x, y)
                            .iter()
                            .map(|&v| (v as i8).unsigned_abs() as u64)
                            .sum::<u64>();
                    }
                }
                s
            };
            modes[ty * tw + tx] = *candidates.iter().min_by_key(|&&m| cost(m)).unwrap();
        }
    }
    let mut res = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            res.push(residual(
                modes[(y >> size_bits) * tw + (x >> size_bits)],
                x,
                y,
            ));
        }
    }

    let mut bw = BitWriter {
        out: Vec::new(),
        buffer: 0,
        nbits: 0,
    };
    bw.write_bits(0x2f, 8);
    bw.write_bits(width as u64 - 1, 14);
    bw.write_bits(height as u64 - 1, 14);
    bw.write_bits(1, 1); // alpha_is_used
    bw.write_bits(0, 3); // version
    // 変換は符号化で適用した順に書く（デコーダは逆順に戻す）。
    bw.write_bits(1, 1);
    bw.write_bits(2, 2); // SUBTRACT_GREEN
    bw.write_bits(1, 1);
    bw.write_bits(0, 2); // PREDICTOR
    bw.write_bits((size_bits - 2) as u64, 3);
    bw.write_bits(0, 1); // サブ画像: カラーキャッシュなし
    let sub: Vec<[u8; 4]> = modes.iter().map(|&m| [0, m, 0, 255]).collect();
    write_image_data(&mut bw, &sub);
    bw.write_bits(0, 1); // 変換はここまで
    bw.write_bits(0, 1); // カラーキャッシュなし
    bw.write_bits(0, 1); // メタハフマンなし
    write_image_data(&mut bw, &res);
    bw.flush();

    let frame = bw.out;
    let mut out = Vec::with_capacity(frame.len() + 21);
    out.extend_from_slice(b"RIFF");
    let padded = frame.len() + (frame.len() & 1);
    out.extend_from_slice(&((padded + 12) as u32).to_le_bytes());
    out.extend_from_slice(b"WEBPVP8L");
    out.extend_from_slice(&(frame.len() as u32).to_le_bytes());
    out.extend_from_slice(&frame);
    if frame.len() & 1 == 1 {
        out.push(0);
    }
    Some(out)
}

fn avg2(a: [u8; 4], b: [u8; 4]) -> [u8; 4] {
    std::array::from_fn(|c| ((a[c] as u16 + b[c] as u16) / 2) as u8)
}

fn clamp255(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// VP8L 仕様 4.1 の予測子（画素は RGBA のメモリ順。モード 0 は ARGB 0xff000000）。
fn predict(mode: u8, l: [u8; 4], t: [u8; 4], tr: [u8; 4], tl: [u8; 4]) -> [u8; 4] {
    match mode {
        0 => [0, 0, 0, 255],
        1 => l,
        2 => t,
        3 => tr,
        4 => tl,
        5 => avg2(avg2(l, tr), t),
        6 => avg2(l, tl),
        7 => avg2(l, t),
        8 => avg2(tl, t),
        9 => avg2(t, tr),
        10 => avg2(avg2(l, tl), avg2(t, tr)),
        11 => {
            let dist =
                |a: [u8; 4]| -> i32 { (0..4).map(|c| (a[c] as i32 - tl[c] as i32).abs()).sum() };
            if dist(t) < dist(l) { l } else { t }
        }
        12 => std::array::from_fn(|c| clamp255(l[c] as i32 + t[c] as i32 - tl[c] as i32)),
        _ => {
            let a = avg2(l, t);
            std::array::from_fn(|c| clamp255(a[c] as i32 + (a[c] as i32 - tl[c] as i32) / 2))
        }
    }
}

struct BitWriter {
    out: Vec<u8>,
    buffer: u64,
    nbits: u8,
}

impl BitWriter {
    fn write_bits(&mut self, bits: u64, nbits: u8) {
        if nbits == 0 {
            return;
        }
        self.buffer |= bits << self.nbits;
        self.nbits += nbits;
        if self.nbits >= 64 {
            self.out.extend_from_slice(&self.buffer.to_le_bytes());
            self.nbits -= 64;
            self.buffer = bits.checked_shr(u32::from(nbits - self.nbits)).unwrap_or(0);
        }
    }

    fn flush(&mut self) {
        if !self.nbits.is_multiple_of(8) {
            self.write_bits(0, 8 - self.nbits % 8);
        }
        if self.nbits > 0 {
            self.out
                .extend_from_slice(&self.buffer.to_le_bytes()[..self.nbits as usize / 8]);
            self.buffer = 0;
            self.nbits = 0;
        }
    }
}

fn write_single_entry_huffman_tree(w: &mut BitWriter, symbol: u8) {
    w.write_bits(1, 2);
    if symbol <= 1 {
        w.write_bits(0, 1);
        w.write_bits(u64::from(symbol), 1);
    } else {
        w.write_bits(1, 1);
        w.write_bits(u64::from(symbol), 8);
    }
}

/// 長さ制限つきハフマン符号を作る。使われる記号が 1 個以下なら false（単一エントリ木を使う）。
fn build_huffman_tree(
    frequencies: &[u32],
    lengths: &mut [u8],
    codes: &mut [u16],
    length_limit: u8,
) -> bool {
    if frequencies.iter().filter(|&&f| f > 0).count() <= 1 {
        lengths.fill(0);
        codes.fill(0);
        return false;
    }

    #[derive(Eq, PartialEq, Copy, Clone, Debug)]
    struct Item(u32, u16);
    impl Ord for Item {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            other.0.cmp(&self.0)
        }
    }
    impl PartialOrd for Item {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }

    let mut internal_nodes = Vec::new();
    let mut nodes = BinaryHeap::from_iter(
        frequencies
            .iter()
            .enumerate()
            .filter(|(_, f)| **f > 0)
            .map(|(i, &f)| Item(f, i as u16)),
    );
    while nodes.len() > 1 {
        let Item(frequency1, index1) = nodes.pop().unwrap();
        let mut root = nodes.peek_mut().unwrap();
        internal_nodes.push((index1, root.1));
        *root = Item(
            frequency1 + root.0,
            internal_nodes.len() as u16 + frequencies.len() as u16 - 1,
        );
    }

    lengths.fill(0);
    let mut stack = vec![(nodes.pop().unwrap().1, 0)];
    while let Some((node, depth)) = stack.pop() {
        let node = node as usize;
        if node < frequencies.len() {
            lengths[node] = depth as u8;
        } else {
            let (left, right) = internal_nodes[node - frequencies.len()];
            stack.push((left, depth + 1));
            stack.push((right, depth + 1));
        }
    }

    let max_length = *lengths.iter().max().unwrap();
    if max_length > length_limit {
        let mut counts = [0u32; 16];
        for &length in lengths.iter() {
            counts[length.min(length_limit) as usize] += 1;
        }
        let mut total = 0;
        for (i, count) in counts
            .iter()
            .enumerate()
            .skip(1)
            .take(length_limit as usize)
        {
            total += count << (length_limit as usize - i);
        }
        while total > 1u32 << length_limit {
            let mut i = length_limit as usize - 1;
            while counts[i] == 0 {
                i -= 1;
            }
            counts[i] -= 1;
            counts[length_limit as usize] -= 1;
            counts[i + 1] += 2;
            total -= 1;
        }
        let mut len = length_limit;
        let mut indexes = frequencies.iter().copied().enumerate().collect::<Vec<_>>();
        indexes.sort_unstable_by_key(|&(_, f)| f);
        for &(i, f) in &indexes {
            if f > 0 {
                while counts[len as usize] == 0 {
                    len -= 1;
                }
                lengths[i] = len;
                counts[len as usize] -= 1;
            }
        }
    }

    codes.fill(0);
    let mut code = 0u32;
    for len in 1..=length_limit {
        for (i, &length) in lengths.iter().enumerate() {
            if length == len {
                codes[i] = (code as u16).reverse_bits() >> (16 - len);
                code += 1;
            }
        }
        code <<= 1;
    }
    true
}

fn write_huffman_tree(
    w: &mut BitWriter,
    frequencies: &[u32],
    lengths: &mut [u8],
    codes: &mut [u16],
) {
    if !build_huffman_tree(frequencies, lengths, codes, 15) {
        // 記号が 1 種類だけ。緑は必ずリテラル（0..=255）を含むので 8bit に収まる。
        let symbol = frequencies.iter().position(|&f| f > 0).unwrap_or(0);
        return write_single_entry_huffman_tree(w, symbol as u8);
    }

    let mut cl_lengths = [0u8; 16];
    let mut cl_codes = [0u16; 16];
    let mut cl_freq = [0u32; 16];
    for &length in lengths.iter() {
        cl_freq[length as usize] += 1;
    }
    let single = !build_huffman_tree(&cl_freq, &mut cl_lengths, &mut cl_codes, 7);

    const ORDER: [usize; 19] = [
        17, 18, 0, 1, 2, 3, 4, 5, 16, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15,
    ];
    w.write_bits(0, 1);
    w.write_bits(19 - 4, 4);
    for i in ORDER {
        if i > 15 || cl_freq[i] == 0 {
            w.write_bits(0, 3);
        } else if single {
            w.write_bits(1, 3);
        } else {
            w.write_bits(u64::from(cl_lengths[i]), 3);
        }
    }

    match lengths.len() {
        256 => {
            w.write_bits(1, 1); // max_symbol あり
            w.write_bits(3, 3);
            w.write_bits(254, 8);
        }
        280 => w.write_bits(0, 1),
        _ => unreachable!("緑 (280) と赤・青・アルファ (256) の木だけを書く"),
    }

    if !single {
        for &len in lengths.iter() {
            w.write_bits(u64::from(cl_codes[len as usize]), cl_lengths[len as usize]);
        }
    }
}

/// 長さ `len` (5..=4096) の prefix 記号と extra ビット数。
const fn length_to_symbol(len: u16) -> (u16, u8) {
    let len = len - 1;
    let highest_bit = len.ilog2() as u16;
    let second_highest_bit = (len >> (highest_bit - 1)) & 1;
    let extra_bits = highest_bit - 1;
    (2 * highest_bit + second_highest_bit, extra_bits as u8)
}

/// 連長 `run` の (緑アルファベット上の記号, extra ビット数, extra 値)。
fn run_symbol(run: usize) -> (usize, u8, u64) {
    if run <= 4 {
        (256 + run - 1, 0, 0)
    } else {
        let (s, e) = length_to_symbol(run as u16);
        (256 + s as usize, e, (run as u64 - 1) & ((1 << e) - 1))
    }
}

/// 画素列（RGBA のメモリ順）を、同一画素の繰り返しを距離 1 の後方参照にして符号化する。
fn write_image_data(w: &mut BitWriter, pix: &[[u8; 4]]) {
    let mut fg = [0u32; 280];
    let mut fr = [0u32; 256];
    let mut fb = [0u32; 256];
    let mut fa = [0u32; 256];
    let mut syms: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    while i < pix.len() {
        let q = pix[i];
        fr[q[0] as usize] += 1;
        fg[q[1] as usize] += 1;
        fb[q[2] as usize] += 1;
        fa[q[3] as usize] += 1;
        let mut run = 0;
        while run < 4096 && i + 1 + run < pix.len() && pix[i + 1 + run] == q {
            run += 1;
        }
        if run > 0 {
            fg[run_symbol(run).0] += 1;
        }
        syms.push((i, run));
        i += 1 + run;
    }

    let (mut lg, mut cg) = ([0u8; 280], [0u16; 280]);
    let (mut lr, mut cr) = ([0u8; 256], [0u16; 256]);
    let (mut lb, mut cb) = ([0u8; 256], [0u16; 256]);
    let (mut la, mut ca) = ([0u8; 256], [0u16; 256]);
    write_huffman_tree(w, &fg, &mut lg, &mut cg);
    write_huffman_tree(w, &fr, &mut lr, &mut cr);
    write_huffman_tree(w, &fb, &mut lb, &mut cb);
    write_huffman_tree(w, &fa, &mut la, &mut ca);
    // 距離記号 1 = 距離コード 2 = (xi=1, yi=0)、つまり 1 つ左の画素。
    write_single_entry_huffman_tree(w, 1);

    for &(idx, run) in &syms {
        let q = pix[idx];
        let (g, r, b, a) = (q[1] as usize, q[0] as usize, q[2] as usize, q[3] as usize);
        let code = u64::from(cg[g])
            | (u64::from(cr[r]) << lg[g])
            | (u64::from(cb[b]) << (lg[g] + lr[r]))
            | (u64::from(ca[a]) << (lg[g] + lr[r] + lb[b]));
        w.write_bits(code, lg[g] + lr[r] + lb[b] + la[a]);
        if run > 0 {
            let (s, e, v) = run_symbol(run);
            w.write_bits(u64::from(cg[s]), lg[s]);
            w.write_bits(v, e);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg(seed: &mut u64) -> u32 {
        *seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (*seed >> 33) as u32
    }

    fn image(w: u32, h: u32, alpha: bool, seed: u64) -> Vec<u8> {
        let mut s = seed;
        let mut v = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let n = lcg(&mut s) % 7;
                let flat = (x / 12 + y / 9) % 3 == 0;
                let px = if flat {
                    [30, 120, 210]
                } else {
                    [
                        ((x * 3 + n) % 256) as u8,
                        ((y * 5 + n) % 256) as u8,
                        ((x + y + n) % 256) as u8,
                    ]
                };
                let a = if !alpha {
                    255
                } else if x % 9 == 0 {
                    0
                } else {
                    (y * 37 % 256) as u8
                };
                v.extend_from_slice(&[px[0], px[1], px[2], a]);
            }
        }
        v
    }

    fn assert_roundtrip(w: u32, h: u32, rgba: &[u8], effort: Effort) {
        let webp = encode(w, h, rgba, effort).unwrap();
        assert_eq!(&webp[0..4], b"RIFF");
        assert_eq!(&webp[8..16], b"WEBPVP8L");
        let (dw, dh, back) = noiria_core::codec::webp::decode_rgba(&webp).unwrap();
        assert_eq!((dw, dh), (w, h));
        assert!(back == rgba, "{w}x{h} {effort:?}: 画素が一致しない");
    }

    #[test]
    fn roundtrips_bit_exactly_through_the_engine_decoder() {
        for (w, h) in [(1u32, 1u32), (2, 1), (1, 3), (17, 13), (33, 31), (100, 64)] {
            for alpha in [false, true] {
                let img = image(w, h, alpha, (w * 7 + h) as u64);
                for effort in [Effort::Default, Effort::High] {
                    assert_roundtrip(w, h, &img, effort);
                }
            }
        }
    }

    #[test]
    fn every_predictor_mode_roundtrips() {
        let (w, h) = (128u32, 96u32);
        let mut s = 5u64;
        let rgba: Vec<u8> = (0..w * h * 4).map(|_| lcg(&mut s) as u8).collect();
        for mode in 0..14 {
            let webp = encode_with(w, h, &rgba, 5, &[mode]).unwrap();
            let (_, _, back) = noiria_core::codec::webp::decode_rgba(&webp).unwrap();
            assert!(back == rgba, "モード {mode}");
        }
        assert_roundtrip(w, h, &rgba, Effort::High);
        let solid = [9u8, 8, 7, 255].repeat((w * h) as usize);
        assert_roundtrip(w, h, &solid, Effort::High);
        let long_runs = [0u8, 0, 0, 0].repeat(5000);
        assert_roundtrip(100, 50, &long_runs, Effort::Default);
    }

    #[test]
    fn output_is_deterministic_and_rejects_bad_dimensions() {
        let img = image(40, 30, true, 3);
        assert_eq!(
            encode(40, 30, &img, Effort::High),
            encode(40, 30, &img, Effort::High)
        );
        assert!(encode(0, 1, &[], Effort::Default).is_none());
        assert!(encode(16385, 1, &vec![0; 16385 * 4], Effort::Default).is_none());
        assert!(encode(40, 29, &img, Effort::Default).is_none());
    }

    #[test]
    fn grid_preprocessor_keeps_rgb_within_one_and_alpha_exact() {
        let mut s = 11u64;
        let original: Vec<u8> = (0..4096 * 4).map(|_| lcg(&mut s) as u8).collect();
        let mut q = original.clone();
        near_lossless_grid(&mut q);
        for (a, b) in original.as_chunks::<4>().0.iter().zip(q.as_chunks::<4>().0) {
            assert_eq!(a[3], b[3], "アルファは変えない");
            if a[3] == 0 {
                assert_eq!(&b[..3], &[0, 0, 0]);
            } else {
                for c in 0..3 {
                    assert!((a[c] as i32 - b[c] as i32).abs() <= 1);
                    assert_eq!(b[c] % 3, 0);
                }
            }
        }
        let mut edge = vec![0u8, 1, 2, 255, 253, 254, 255, 255];
        near_lossless_grid(&mut edge);
        assert_eq!(edge, [0, 0, 3, 255, 252, 255, 255, 255]);
    }

    #[test]
    fn grid_level_two_keeps_rgb_within_two_and_alpha_exact() {
        let mut s = 23u64;
        let original: Vec<u8> = (0..4096 * 4).map(|_| lcg(&mut s) as u8).collect();
        let mut q0 = original.clone();
        near_lossless_grid_level(&mut q0, 0);
        assert_eq!(q0, original);

        let mut q2 = original.clone();
        near_lossless_grid_level(&mut q2, 2);
        for (a, b) in original
            .as_chunks::<4>()
            .0
            .iter()
            .zip(q2.as_chunks::<4>().0)
        {
            assert_eq!(a[3], b[3], "アルファは変えない");
            if a[3] == 0 {
                assert_eq!(&b[..3], &[0, 0, 0]);
            } else {
                for c in 0..3 {
                    assert!((a[c] as i32 - b[c] as i32).abs() <= 2);
                    assert_eq!(b[c] % 5, 0);
                }
            }
        }
        let mut edge = vec![0u8, 2, 3, 255, 252, 253, 255, 255];
        near_lossless_grid_level(&mut edge, 2);
        assert_eq!(edge, [0, 0, 5, 255, 250, 255, 255, 255]);
    }

    #[test]
    fn strip_invisible_rgb_only_zeroes_fully_transparent_pixels() {
        let mut rgba = vec![10, 20, 30, 0, 40, 50, 60, 1, 70, 80, 90, 255, 0, 0, 0, 0];
        assert!(strip_invisible_rgb(&mut rgba));
        assert_eq!(
            rgba,
            [0, 0, 0, 0, 40, 50, 60, 1, 70, 80, 90, 255, 0, 0, 0, 0]
        );
        assert!(!strip_invisible_rgb(&mut rgba));
    }
}

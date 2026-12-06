//! NIMG: noiria 独自のロスレス RGBA 画像形式（pak 内の画像用）。
//!
//! v1 / v2 の両方を復号でき、`encode` は v2 を出力する。
//!
//! 変換 (v2):
//! - 全ゼロ透過余白（`[0, 0, 0, 0]`）の可逆タイトクロップ（`FLAG_CROP`）
//! - 適応色変換（Subtract-Green / 8bit wrap YCoCg-R / 無変換）
//! - 16px タイルごとの 16 種空間予測（Sub/Up/Avg/Paeth/MED + 10 種線形予測 + 2 左画素）
//! - 残差を zigzag で 1 バイト記号化し、3 段階の文脈モデル（4 / 19 / 35 文脈）から
//!   最小のものを静的 12bit rANS（32bit 状態・16bit 出力語）で符号化
//! - 画像を水平ストリップに分割し、各ストリップ内部を 8 レーン水平サブストリップ並列
//!   （`FLAG_LANES8`、x86_64 AVX2 で 8 画素同時復号）でインターリーブ符号化
//!
//! ```text
//! offset size
//! 0      4    "NIMG"
//! 4      1    version (= 1 or 2)
//! 5      1    flags:
//!               v1: bit0 = alpha, bit1 = ctx (他は 0)
//!               v2: bit0 = alpha, bit1..2 = ctx_mode (0:4, 1:19, 2:35),
//!                   bit3..4 = color (0:SG, 1:YCoCgR8, 2:None),
//!                   bit5 = crop, bit6 = lanes8, bit7 = 0
//! 6      4    width  (u32 LE)
//! 10     4    height (u32 LE)
//! 14     1    tile_shift（タイル一辺 = 1 << tile_shift）
//! 15     1    strip_count（v2 の全ゼロクロップ時のみ 0 を許可）
//! 16     4    tables_len (u32 LE)
//! [v2 & crop]
//! 20     16   crop_x, crop_y, crop_w, crop_h (u32 LE x 4)
//! ..     4*n  ストリップごとの rANS ストリームのバイト長 (u32 LE)
//! ..     ⌈tiles/2⌉  タイルごとの予測モード（下位ニブルが先）
//! ..     tables_len  文脈ごとの疎な頻度表（Elias gamma のビット列）
//! ..     ストリップの rANS ストリーム（16bit LE 語）を順に連結
//! ```
//!
//! デコーダは外部入力をすべて検査し、不正な入力は panic せず Err を返す
//! （ストリームの語数とデコード後の全 rANS 状態まで照合するので、途中の破損も検出する）。

use std::sync::Mutex;

use anyhow::{Context, Result, ensure};

use crate::pixmap::{Pixmap, checked_dims};

pub const MAGIC: &[u8; 4] = b"NIMG";
const VERSION_V1: u8 = 1;
const VERSION_V2: u8 = 2;
const HEADER_LEN: usize = 20;

const FLAG_ALPHA: u8 = 0x01;
const FLAG_V1_CTX: u8 = 0x02;
const CTX_SHIFT: u8 = 1;
const CTX_MASK: u8 = 0x06;
const COLOR_SHIFT: u8 = 3;
const COLOR_MASK: u8 = 0x18;
const FLAG_CROP: u8 = 0x20;
const FLAG_LANES8: u8 = 0x40;

const TILE_SHIFT_V2: u32 = 4;
const MAX_TILE_SHIFT: u8 = 14;
pub const MAX_STRIPS: usize = 64;
/// 常駐スレッドプールを使う最小画素数（crop 後）。
const PARALLEL_MIN_PIXELS: usize = 65_536;
/// 8 レーンインターリーブの初期状態オーバーヘッドを回収できる最小画素数。
const LANES8_MIN_PIXELS: usize = 16_384;

const PROB_BITS: u32 = 12;
const PROB_SCALE: u32 = 1 << PROB_BITS;
const PROB_MASK: u32 = PROB_SCALE - 1;
const RANS_L: u32 = 1 << 16;

const MODES_V1: u8 = 5;
const MODES_V2: u8 = 16;

const NCTX_COMPACT: usize = 19;
const CTX_G: usize = 0; // 6 文脈: 周辺の G の変化量
const CTX_R: usize = 6; // 5 文脈: G 残差の大きさ
const CTX_B: usize = 11; // 5 文脈: G/R 残差の大きさ
const CTX_A: usize = 16; // 3 文脈: 周辺が全不透明/全透明/その他

const RICH_NG: usize = 8;
const RICH_NR: usize = 4;
const RICH_NA: usize = 3;
const RICH_R_BASE: usize = RICH_NG; // 8..20 (12 文脈)
const RICH_B_BASE: usize = RICH_R_BASE + RICH_NR * RICH_NA; // 20..32 (12 文脈)
const RICH_A_BASE: usize = RICH_B_BASE + RICH_NR * RICH_NA; // 32..35 (3 文脈)
const NCTX_RICH: usize = RICH_A_BASE + 3; // 35

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum CtxMode {
    None = 0,
    Compact = 1,
    Rich = 2,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
enum ColorXform {
    SubtractGreen = 0,
    YCoCgR8 = 1,
    Identity = 2,
}

impl CtxMode {
    fn table_count(self, version: u8, alpha: bool) -> usize {
        if version == VERSION_V1 {
            return NCTX_COMPACT;
        }
        match self {
            Self::None => {
                if alpha {
                    4
                } else {
                    3
                }
            }
            Self::Compact => {
                if alpha {
                    NCTX_COMPACT
                } else {
                    CTX_A
                }
            }
            Self::Rich => {
                if alpha {
                    NCTX_RICH
                } else {
                    RICH_A_BASE
                }
            }
        }
    }
}

const fn bucket_table(edges: &[u16]) -> [u8; 256] {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let mut b = 0;
        while b < edges.len() && i as u16 > edges[b] {
            b += 1;
        }
        t[i] = b as u8;
        i += 1;
    }
    t
}

static QG: [u8; 256] = bucket_table(&[0, 2, 6, 14, 30]);
static QR: [u8; 256] = bucket_table(&[0, 2, 6, 14]);
static QG_RICH: [u8; 256] = bucket_table(&[0, 2, 5, 10, 18, 32, 64]);
static QR_RICH: [u8; 256] = bucket_table(&[0, 3, 10]);
static QA_RICH: [u8; 256] = bucket_table(&[4, 16]);

/// 13 種の線形予測子 `(wa*a + wb*b + wc*c + wtr*tr + bias) >> 2` の係数表。
/// モード 3 (Paeth), 4 (MED), 15 (a2) は専用分岐で処理する。
const LIN_WEIGHTS: [[i32; 5]; 16] = [
    [4, 0, 0, 0, 0],  // 0: a
    [0, 4, 0, 0, 0],  // 1: b
    [2, 2, 0, 0, 0],  // 2: (a + b) >> 1
    [0, 0, 0, 0, 0],  // 3: Paeth
    [0, 0, 0, 0, 0],  // 4: MED
    [2, 0, 0, 2, 0],  // 5: (a + tr) >> 1
    [0, 2, 0, 2, 0],  // 6: (b + tr) >> 1
    [3, 3, -2, 0, 0], // 7: (3a + 3b - 2c) >> 2
    [3, 3, -2, 0, 2], // 8: (3a + 3b - 2c + 2) >> 2
    [0, 0, 0, 4, 0],  // 9: tr
    [2, 2, -1, 1, 0], // 10: (2a + 2b - c + tr) >> 2
    [2, 1, 0, 1, 2],  // 11: (2a + b + tr + 2) >> 2
    [4, 4, -4, 0, 0], // 12: a + b - c
    [4, 0, -2, 2, 0], // 13: a + ((tr - c) >> 1)
    [2, 4, -2, 0, 0], // 14: b + ((a - c) >> 1)
    [0, 0, 0, 0, 0],  // 15: a2 (2 左)
];

type Px = [i16; 4];

#[inline(always)]
fn predict_v2(mode: u8, a: i32, b: i32, c: i32, tr: i32, a2: i32) -> i32 {
    match mode {
        0 => a,
        1 => b,
        2 => (a + b) >> 1,
        3 => {
            let p = a + b - c;
            let pa = (p - a).abs();
            let pb = (p - b).abs();
            let pc = (p - c).abs();
            if pa <= pb && pa <= pc {
                a
            } else if pb <= pc {
                b
            } else {
                c
            }
        }
        4 => {
            let (lo, hi) = if a < b { (a, b) } else { (b, a) };
            (a + b - c).clamp(lo, hi)
        }
        5 => (a + tr) >> 1,
        6 => (b + tr) >> 1,
        7 => (3 * a + 3 * b - 2 * c) >> 2,
        8 => (3 * a + 3 * b - 2 * c + 2) >> 2,
        9 => tr,
        10 => (2 * a + 2 * b - c + tr) >> 2,
        11 => (2 * a + b + tr + 2) >> 2,
        12 => a + b - c,
        13 => a + ((tr - c) >> 1),
        14 => b + ((a - c) >> 1),
        _ => a2,
    }
}

/// 残差を 256 で wrap して符号付き 8bit とみなし、zigzag で 0..=255 へ写す。
#[inline(always)]
fn zigzag(e: i32) -> u8 {
    let e = e as u8 as i8 as i32;
    ((e << 1) ^ (e >> 31)) as u8
}

#[inline(always)]
fn unzigzag(s: u8) -> i32 {
    ((s >> 1) as i32) ^ -((s & 1) as i32)
}

#[inline(always)]
fn g_ctx_compact(a: i32, b: i32, c: i32, tr: i32) -> usize {
    let act = (a - c).unsigned_abs() + (b - c).unsigned_abs() + (b - tr).unsigned_abs();
    CTX_G + QG[act.min(255) as usize] as usize
}

#[inline(always)]
fn a_ctx_offset(a: i32, b: i32, c: i32) -> usize {
    match (a == b && b == c, a) {
        (true, 255) => 0,
        (true, 0) => 1,
        _ => 2,
    }
}

#[inline(always)]
fn g_ctx_rich(a: i32, b: i32, c: i32, tr: i32, ea: i32, eb: i32) -> usize {
    let act = (a - c).abs() + (b - c).abs() + (b - tr).abs() + ea + eb;
    QG_RICH[act.min(255) as usize] as usize
}

#[inline(always)]
fn chroma_ctx_rich(base: usize, ref_sym: u8, act: i32) -> usize {
    base + QR_RICH[ref_sym as usize] as usize * RICH_NA + QA_RICH[act.min(255) as usize] as usize
}

#[inline(always)]
fn act3(a: i32, b: i32, c: i32, tr: i32) -> i32 {
    (a - c).abs() + (b - c).abs() + (b - tr).abs()
}

/// 除算なしの厳密 `round(v * a / 255)`（全 `v, a ∈ 0..=255` で `(v * a + 127) / 255` と一致）。
#[inline(always)]
fn premul_u8(v: i32, a: i32) -> u8 {
    let p = v * a + 128;
    ((p + (p >> 8)) >> 8) as u8
}

/// 高さ `h` を `n` 本（`1 <= n <= h`。どのストリップも 1 行以上）に均等分割した行範囲。
fn strip_bounds(h: usize, n: usize) -> Vec<(usize, usize)> {
    (0..n).map(|i| (i * h / n, (i + 1) * h / n)).collect()
}

fn sub_bounds_8(sh: usize) -> [(usize, usize); 8] {
    std::array::from_fn(|k| (k * sh / 8, (k + 1) * sh / 8))
}

#[inline(always)]
fn color_forward(xform: ColorXform, p: [u8; 4]) -> Px {
    let (r, g, b, a) = (p[0] as i32, p[1] as i32, p[2] as i32, p[3] as i16);
    match xform {
        ColorXform::SubtractGreen => [g as i16, (r - g) as i16, (b - g) as i16, a],
        ColorXform::YCoCgR8 => {
            let co = (r - b) as u8 as i8 as i32;
            let t = (b + (co >> 1)) & 255;
            let cg = (g - t) as u8 as i8 as i32;
            let y = (t + (cg >> 1)) & 255;
            [y as i16, co as i16, cg as i16, a]
        }
        ColorXform::Identity => [g as i16, r as i16, b as i16, a],
    }
}

/// `pred` + `unzigzag(s)` から色空間ごとの格納値 `Px` と出力 RGB を復元する。
#[inline(always)]
fn color_reconstruct(xform: ColorXform, v0: i32, v1: i32, v2: i32, al: i32) -> (Px, i32, i32, i32) {
    match xform {
        ColorXform::SubtractGreen => {
            let g = v0 & 255;
            let r = (g + (v1 & 255)) & 255;
            let b = (g + (v2 & 255)) & 255;
            (
                [g as i16, (r - g) as i16, (b - g) as i16, al as i16],
                r,
                g,
                b,
            )
        }
        ColorXform::YCoCgR8 => {
            let y = v0 & 255;
            let co = (v1 as u8 as i8) as i32;
            let cg = (v2 as u8 as i8) as i32;
            let t = (y - (cg >> 1)) & 255;
            let g = (t + cg) & 255;
            let b = (t - (co >> 1)) & 255;
            let r = (b + co) & 255;
            ([y as i16, co as i16, cg as i16, al as i16], r, g, b)
        }
        ColorXform::Identity => {
            let g = v0 & 255;
            let r = v1 & 255;
            let b = v2 & 255;
            ([g as i16, r as i16, b as i16, al as i16], r, g, b)
        }
    }
}

/// 行ごとの近傍バッファ。添字 `x + 1` が画素 `x`、0 と `w + 1` は端の複製。
struct Rows {
    prev: Vec<Px>,
    cur: Vec<Px>,
    prev_err: Vec<[u8; 3]>,
    cur_err: Vec<[u8; 3]>,
}

impl Rows {
    fn new(w: usize) -> Self {
        Self {
            prev: vec![[0; 4]; w + 2],
            cur: vec![[0; 4]; w + 2],
            prev_err: vec![[0; 3]; w + 2],
            cur_err: vec![[0; 3]; w + 2],
        }
    }

    fn start_strip(&mut self) {
        self.prev.fill([0; 4]);
        self.prev_err.fill([0; 3]);
    }

    fn start_row(&mut self) {
        let w = self.prev.len() - 2;
        self.prev[0] = self.prev[1];
        self.prev[w + 1] = self.prev[w];
        self.cur[0] = self.prev[1];
    }

    fn end_row(&mut self) {
        std::mem::swap(&mut self.prev, &mut self.cur);
        std::mem::swap(&mut self.prev_err, &mut self.cur_err);
    }
}

// ------------------------------------------------------------------ エンコーダ

struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl BitWriter {
    fn put(&mut self, v: u32, bits: u32) {
        self.acc |= (v as u64) << self.n;
        self.n += bits;
        while self.n >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }

    /// Elias gamma（`v >= 1`）。
    fn gamma(&mut self, v: u32) {
        let nb = 32 - v.leading_zeros();
        self.put(0, nb - 1);
        self.put(1, 1);
        self.put(v & ((1 << (nb - 1)) - 1), nb - 1);
    }

    fn finish(mut self) -> Vec<u8> {
        if self.n > 0 {
            self.out.push(self.acc as u8);
        }
        self.out
    }
}

/// 出現回数を合計 `PROB_SCALE` の頻度へ正規化する（出現した記号は必ず 1 以上）。
fn normalize(hist: &[u32; 256]) -> [u32; 256] {
    let total: u64 = hist.iter().map(|&v| v as u64).sum();
    let mut f = [0u32; 256];
    if total == 0 {
        return f;
    }
    for (fi, &h) in f.iter_mut().zip(hist) {
        if h > 0 {
            *fi = ((h as u64 * PROB_SCALE as u64 / total) as u32).max(1);
        }
    }
    let mut diff = PROB_SCALE as i64 - f.iter().map(|&v| v as i64).sum::<i64>();
    while diff != 0 {
        let mi = (0..256)
            .max_by_key(|&i| (f[i], std::cmp::Reverse(i)))
            .unwrap();
        if diff > 0 {
            f[mi] += diff as u32;
            diff = 0;
        } else {
            let take = ((-diff) as u32).min(f[mi] - 1);
            f[mi] -= take;
            diff += take as i64;
        }
    }
    f
}

fn gamma_bits(v: u32) -> u64 {
    2 * (32 - v.leading_zeros()) as u64 - 1
}

/// 頻度表の符号長（ビット）と正規化確率に基づく rANS ストリーム推定ビット長。
fn estimate_coded_bits(hists: &[[u32; 256]], freqs: &[[u32; 256]]) -> f64 {
    let mut table_bits = 0u64;
    let mut sym_bits = 0.0f64;
    let scale = PROB_SCALE as f64;
    for (hist, freq) in hists.iter().zip(freqs) {
        let mut nnz = 0u32;
        let mut last = -1i32;
        for (i, (&h, &fi)) in hist.iter().zip(freq).enumerate() {
            if fi > 0 {
                nnz += 1;
                table_bits += gamma_bits((i as i32 - last) as u32) + gamma_bits(fi);
                last = i as i32;
                if h > 0 {
                    sym_bits += h as f64 * (scale / fi as f64).log2();
                }
            }
        }
        table_bits += gamma_bits(nnz + 1);
    }
    table_bits as f64 + sym_bits
}

fn encode_tables(freqs: &[[u32; 256]]) -> Vec<u8> {
    let mut bw = BitWriter {
        out: Vec::new(),
        acc: 0,
        n: 0,
    };
    for f in freqs {
        let nnz = f.iter().filter(|&&v| v > 0).count() as u32;
        bw.gamma(nnz + 1);
        let mut last: i32 = -1;
        for (i, &fi) in f.iter().enumerate() {
            if fi > 0 {
                bw.gamma((i as i32 - last) as u32);
                bw.gamma(fi);
                last = i as i32;
            }
        }
    }
    bw.finish()
}

fn build_starts(freqs: &[[u32; 256]]) -> Vec<[u32; 256]> {
    freqs
        .iter()
        .map(|f| {
            let mut st = [0u32; 256];
            let mut acc = 0;
            for (s, &fi) in st.iter_mut().zip(f) {
                *s = acc;
                acc += fi;
            }
            st
        })
        .collect()
}

/// 全ゼロ（`[0, 0, 0, 0]`）の外周マージンを除いたタイト外接矩形を返す。
/// `a == 0` でも `r|g|b != 0` の画素は非ゼロ扱いなので、枠外は必ず全ゼロになり
/// `decode_rgba` のビット完全一致が保たれる。
fn tight_nonzero_bbox(w: usize, h: usize, pixels: &[[u8; 4]]) -> (usize, usize, usize, usize) {
    let mut min_x = w;
    let mut max_x = 0usize;
    let mut min_y = h;
    let mut max_y = 0usize;
    for y in 0..h {
        let row = &pixels[y * w..(y + 1) * w];
        let mut row_first = None;
        let mut row_last = 0usize;
        for (x, &p) in row.iter().enumerate() {
            if u32::from_ne_bytes(p) != 0 {
                if row_first.is_none() {
                    row_first = Some(x);
                }
                row_last = x;
            }
        }
        if let Some(x0) = row_first {
            if min_y == h {
                min_y = y;
            }
            max_y = y;
            min_x = min_x.min(x0);
            max_x = max_x.max(row_last);
        }
    }
    if min_y == h {
        (0, 0, 0, 0)
    } else {
        (min_x, min_y, max_x - min_x + 1, max_y - min_y + 1)
    }
}

/// 4 行おきの MED 残差ビット長総和で最適な色変換を高速に選ぶ。
fn pick_color_xform(
    pixels: &[[u8; 4]],
    full_w: usize,
    cx: usize,
    cy: usize,
    cw: usize,
    ch: usize,
    alpha: bool,
) -> ColorXform {
    let step = if ch >= 128 {
        4
    } else if ch >= 32 {
        2
    } else {
        1
    };
    let mut best = ColorXform::SubtractGreen;
    let mut best_cost = u64::MAX;
    let mut prev = vec![[0i16; 4]; cw + 2];
    let mut cur = vec![[0i16; 4]; cw + 2];
    for xform in [
        ColorXform::SubtractGreen,
        ColorXform::YCoCgR8,
        ColorXform::Identity,
    ] {
        let mut cost = 0u64;
        let nch = if alpha { 4 } else { 3 };
        let mut y = 0;
        while y < ch {
            if y == 0 {
                prev.fill([0; 4]);
            } else {
                let pr = &pixels[(cy + y - 1) * full_w + cx..(cy + y - 1) * full_w + cx + cw];
                for (x, &p) in pr.iter().enumerate() {
                    prev[x + 1] = color_forward(xform, p);
                }
                prev[0] = prev[1];
                prev[cw + 1] = prev[cw];
            }
            cur[0] = prev[1];
            let row = &pixels[(cy + y) * full_w + cx..(cy + y) * full_w + cx + cw];
            for (x, &p) in row.iter().enumerate() {
                let v = color_forward(xform, p);
                let (a, b, c) = (cur[x], prev[x + 1], prev[x]);
                for ch_i in 0..nch {
                    let (ai, bi, ci) = (a[ch_i] as i32, b[ch_i] as i32, c[ch_i] as i32);
                    let (lo, hi) = if ai < bi { (ai, bi) } else { (bi, ai) };
                    let pred = (ai + bi - ci).clamp(lo, hi);
                    let z = zigzag(v[ch_i] as i32 - pred);
                    cost += (32 - (z as u32 + 1).leading_zeros()) as u64;
                }
                cur[x + 1] = v;
            }
            y += step;
        }
        if cost < best_cost {
            best_cost = cost;
            best = xform;
        }
    }
    best
}

/// 16 種予測子の残差ビット長コストを 1 チャネルぶん積算する。
#[inline(always)]
fn add_mode_costs(tile: &mut [u64; 16], v: i32, a: i32, b: i32, c: i32, tr: i32, a2: i32) {
    let ab = a + b;
    let p_planar = ab - c;
    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
    let paeth = {
        let pa = (p_planar - a).abs();
        let pb = (p_planar - b).abs();
        let pc = (p_planar - c).abs();
        if pa <= pb && pa <= pc {
            a
        } else if pb <= pc {
            b
        } else {
            c
        }
    };
    let med = p_planar.clamp(lo, hi);
    let t3 = 3 * ab - 2 * c;
    let preds: [i32; 16] = [
        a,
        b,
        ab >> 1,
        paeth,
        med,
        (a + tr) >> 1,
        (b + tr) >> 1,
        t3 >> 2,
        (t3 + 2) >> 2,
        tr,
        (2 * ab - c + tr) >> 2,
        (2 * a + b + tr + 2) >> 2,
        p_planar,
        a + ((tr - c) >> 1),
        b + ((a - c) >> 1),
        a2,
    ];
    for (tc, &pr) in tile.iter_mut().zip(&preds) {
        let z = zigzag(v - pr) as u32;
        *tc += (32 - (z + 1).leading_zeros()) as u64;
    }
}

/// 1 画素の残差と 3 種文脈（Compact / Rich）を記録する単位。
struct SubStripData {
    syms: Vec<u8>,
    ctx_compact: Vec<u8>,
    ctx_rich: Vec<u8>,
}

struct PlaneView<'a> {
    plane: &'a [Px],
    w: usize,
    ntx: usize,
    modes: &'a [u8],
    nch: usize,
}

fn collect_substrip(pv: &PlaneView, (y0, y1): (usize, usize), rows: &mut Rows) -> SubStripData {
    let &PlaneView {
        plane,
        w,
        ntx,
        modes,
        nch,
    } = pv;
    let alpha = nch == 4;
    let n = (y1 - y0) * w * nch;
    let mut syms = Vec::with_capacity(n);
    let mut ctx_compact = Vec::with_capacity(n);
    let mut ctx_rich = Vec::with_capacity(n);
    rows.start_strip();
    for y in y0..y1 {
        rows.start_row();
        let ty = y >> TILE_SHIFT_V2;
        let mut a2 = rows.prev[1];
        let mut err_a = [0u8; 3];
        for x in 0..w {
            let a = rows.cur[x];
            let b = rows.prev[x + 1];
            let c = rows.prev[x];
            let tr = rows.prev[x + 2];
            let eb = rows.prev_err[x + 1];
            let m = if y == y0 {
                0
            } else {
                modes[ty * ntx + (x >> TILE_SHIFT_V2)]
            };
            let v = plane[y * w + x];
            let sg = zigzag(
                v[0] as i32
                    - predict_v2(
                        m,
                        a[0] as i32,
                        b[0] as i32,
                        c[0] as i32,
                        tr[0] as i32,
                        a2[0] as i32,
                    ),
            );
            let sr = zigzag(
                v[1] as i32
                    - predict_v2(
                        m,
                        a[1] as i32,
                        b[1] as i32,
                        c[1] as i32,
                        tr[1] as i32,
                        a2[1] as i32,
                    ),
            );
            let sb = zigzag(
                v[2] as i32
                    - predict_v2(
                        m,
                        a[2] as i32,
                        b[2] as i32,
                        c[2] as i32,
                        tr[2] as i32,
                        a2[2] as i32,
                    ),
            );
            syms.extend_from_slice(&[sg, sr, sb]);
            ctx_compact.extend_from_slice(&[
                g_ctx_compact(a[0] as i32, b[0] as i32, c[0] as i32, tr[0] as i32) as u8,
                (CTX_R + QR[sg as usize] as usize) as u8,
                (CTX_B + QR[sg.max(sr) as usize] as usize) as u8,
            ]);
            ctx_rich.extend_from_slice(&[
                g_ctx_rich(
                    a[0] as i32,
                    b[0] as i32,
                    c[0] as i32,
                    tr[0] as i32,
                    err_a[0] as i32,
                    eb[0] as i32,
                ) as u8,
                chroma_ctx_rich(
                    RICH_R_BASE,
                    sg,
                    act3(a[1] as i32, b[1] as i32, c[1] as i32, tr[1] as i32)
                        + err_a[1] as i32
                        + eb[1] as i32,
                ) as u8,
                chroma_ctx_rich(
                    RICH_B_BASE,
                    sg.max(sr),
                    act3(a[2] as i32, b[2] as i32, c[2] as i32, tr[2] as i32)
                        + err_a[2] as i32
                        + eb[2] as i32,
                ) as u8,
            ]);
            if alpha {
                let sa = zigzag(
                    v[3] as i32
                        - predict_v2(
                            m,
                            a[3] as i32,
                            b[3] as i32,
                            c[3] as i32,
                            tr[3] as i32,
                            a2[3] as i32,
                        ),
                );
                let ao = a_ctx_offset(a[3] as i32, b[3] as i32, c[3] as i32);
                syms.push(sa);
                ctx_compact.push((CTX_A + ao) as u8);
                ctx_rich.push((RICH_A_BASE + ao) as u8);
            }
            rows.cur_err[x + 1] = [sg, sr, sb];
            err_a = [sg, sr, sb];
            a2 = a;
            rows.cur[x + 1] = v;
        }
        rows.end_row();
    }
    SubStripData {
        syms,
        ctx_compact,
        ctx_rich,
    }
}

#[inline(always)]
fn rans_put(x: &mut u32, out: &mut Vec<u16>, freq: u32, start: u32) {
    let x_max = ((RANS_L >> PROB_BITS) << 16) as u64 * freq as u64;
    if *x as u64 >= x_max {
        out.push(*x as u16);
        *x >>= 16;
    }
    *x = ((*x / freq) << PROB_BITS) + (*x % freq) + start;
}

/// straight RGBA8 を NIMG v2 へ符号化する。`strips` はストリップ数の上限
/// （1..=`MAX_STRIPS` に丸め、行数より多くはしない）。出力は入力に対して決定的。
pub fn encode(width: u32, height: u32, rgba: &[u8], strips: usize) -> Result<Vec<u8>> {
    let bytes = checked_dims(width, height).map_err(anyhow::Error::msg)?;
    ensure!(width > 0 && height > 0, "NIMG: 空の画像は符号化できません");
    ensure!(rgba.len() == bytes, "NIMG: RGBA の長さが寸法と一致しません");
    let (w, h) = (width as usize, height as usize);
    let (pixels, _) = rgba.as_chunks::<4>();

    let (cx, cy, cw, ch) = tight_nonzero_bbox(w, h, pixels);
    if cw == 0 {
        // 全画素が [0, 0, 0, 0] の画像。
        let mut out = Vec::with_capacity(HEADER_LEN + 16);
        out.extend_from_slice(MAGIC);
        out.push(VERSION_V2);
        out.push(FLAG_ALPHA | FLAG_CROP);
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.push(TILE_SHIFT_V2 as u8);
        out.push(0); // strip_count = 0
        out.extend_from_slice(&0u32.to_le_bytes()); // tables_len = 0
        for v in [0u32; 4] {
            out.extend_from_slice(&v.to_le_bytes());
        }
        return Ok(out);
    }

    let cropped = (cw, ch) != (w, h) && cw * ch + 16 < w * h;
    let (cx, cy, cw, ch) = if cropped {
        (cx, cy, cw, ch)
    } else {
        (0, 0, w, h)
    };

    let mut alpha = false;
    'scan_a: for y in 0..ch {
        let row = &pixels[(cy + y) * w + cx..(cy + y) * w + cx + cw];
        for p in row {
            if p[3] != 255 {
                alpha = true;
                break 'scan_a;
            }
        }
    }
    let nch = if alpha { 4 } else { 3 };
    let xform = pick_color_xform(pixels, w, cx, cy, cw, ch, alpha);

    let mut plane = Vec::with_capacity(cw * ch);
    for y in 0..ch {
        let row = &pixels[(cy + y) * w + cx..(cy + y) * w + cx + cw];
        for &p in row {
            plane.push(color_forward(xform, p));
        }
    }

    let nstrips = strips.clamp(1, MAX_STRIPS).min(ch);
    let bounds = strip_bounds(ch, nstrips);
    let lanes8 = cw * ch >= LANES8_MIN_PIXELS && bounds.iter().all(|&(y0, y1)| y1 - y0 >= 8);

    let ntx = cw.div_ceil(1 << TILE_SHIFT_V2);
    let nty = ch.div_ceil(1 << TILE_SHIFT_V2);
    let mut rows = Rows::new(cw);

    // タイルごとの予測モード: 全チャネルの zigzag 残差ビット長総和が最小のもの。
    let mut cost = vec![[0u64; MODES_V2 as usize]; ntx * nty];
    for &(y0, y1) in &bounds {
        let sub_list: Vec<(usize, usize)> = if lanes8 {
            sub_bounds_8(y1 - y0)
                .into_iter()
                .map(|(a, b)| (y0 + a, y0 + b))
                .collect()
        } else {
            vec![(y0, y1)]
        };
        for (sy0, sy1) in sub_list {
            rows.start_strip();
            for y in sy0..sy1 {
                rows.start_row();
                let ty = y >> TILE_SHIFT_V2;
                let mut a2 = rows.prev[1];
                if y == sy0 {
                    // 先頭行は常に Sub (mode 0) 固定なのでタイルコストに混ぜない。
                    for x in 0..cw {
                        rows.cur[x + 1] = plane[y * cw + x];
                    }
                    rows.end_row();
                    continue;
                }
                for x in 0..cw {
                    let (a, b, c, tr) = (
                        rows.cur[x],
                        rows.prev[x + 1],
                        rows.prev[x],
                        rows.prev[x + 2],
                    );
                    let v = plane[y * cw + x];
                    let tile = &mut cost[ty * ntx + (x >> TILE_SHIFT_V2)];
                    for ch_i in 0..nch {
                        add_mode_costs(
                            tile,
                            v[ch_i] as i32,
                            a[ch_i] as i32,
                            b[ch_i] as i32,
                            c[ch_i] as i32,
                            tr[ch_i] as i32,
                            a2[ch_i] as i32,
                        );
                    }
                    a2 = a;
                    rows.cur[x + 1] = v;
                }
                rows.end_row();
            }
        }
    }
    let modes: Vec<u8> = cost
        .iter()
        .map(|c| (0..MODES_V2).min_by_key(|&m| c[m as usize]).unwrap())
        .collect();

    // 各ストリップ（lanes8 時は 8 サブストリップ）の記号列と文脈を収集する。
    let mut strip_subs: Vec<Vec<SubStripData>> = Vec::with_capacity(nstrips);
    let mut hist_none = vec![[0u32; 256]; nch];
    let mut hist_compact = vec![[0u32; 256]; CtxMode::Compact.table_count(VERSION_V2, alpha)];
    let mut hist_rich = vec![[0u32; 256]; CtxMode::Rich.table_count(VERSION_V2, alpha)];

    let pv = PlaneView {
        plane: &plane,
        w: cw,
        ntx,
        modes: &modes,
        nch,
    };
    for &(y0, y1) in &bounds {
        let sub_ranges: Vec<(usize, usize)> = if lanes8 {
            sub_bounds_8(y1 - y0)
                .into_iter()
                .map(|(a, b)| (y0 + a, y0 + b))
                .collect()
        } else {
            vec![(y0, y1)]
        };
        let mut subs = Vec::with_capacity(sub_ranges.len());
        for range in sub_ranges {
            let sd = collect_substrip(&pv, range, &mut rows);
            for (i, &sym) in sd.syms.iter().enumerate() {
                hist_none[i % nch][sym as usize] += 1;
                hist_compact[sd.ctx_compact[i] as usize][sym as usize] += 1;
                hist_rich[sd.ctx_rich[i] as usize][sym as usize] += 1;
            }
            subs.push(sd);
        }
        strip_subs.push(subs);
    }

    // 3 種の文脈モデルの推定総ビット長を比べ、最小のものだけ rANS 符号化する。
    let freqs_none: Vec<[u32; 256]> = hist_none.iter().map(normalize).collect();
    let freqs_compact: Vec<[u32; 256]> = hist_compact.iter().map(normalize).collect();
    let freqs_rich: Vec<[u32; 256]> = hist_rich.iter().map(normalize).collect();

    let bits_none = estimate_coded_bits(&hist_none, &freqs_none);
    let bits_compact = estimate_coded_bits(&hist_compact, &freqs_compact);
    let bits_rich = estimate_coded_bits(&hist_rich, &freqs_rich);

    let (ctx_mode, freqs) = if bits_rich <= bits_compact && bits_rich <= bits_none {
        (CtxMode::Rich, freqs_rich)
    } else if bits_compact <= bits_none {
        (CtxMode::Compact, freqs_compact)
    } else {
        (CtxMode::None, freqs_none)
    };

    let starts = build_starts(&freqs);
    let tables = encode_tables(&freqs);

    let ctx_of = |sd: &SubStripData, idx: usize| -> usize {
        match ctx_mode {
            CtxMode::None => idx % nch,
            CtxMode::Compact => sd.ctx_compact[idx] as usize,
            CtxMode::Rich => sd.ctx_rich[idx] as usize,
        }
    };

    let streams: Vec<Vec<u16>> = strip_subs
        .iter()
        .zip(&bounds)
        .map(|(subs, &(y0, y1))| {
            let sh = y1 - y0;
            let mut out: Vec<u16> = Vec::with_capacity(sh * cw * nch / 2);
            if !lanes8 {
                let sd = &subs[0];
                let mut st = [RANS_L; 4];
                for (i, &sym) in sd.syms.iter().enumerate().rev() {
                    let c = ctx_of(sd, i);
                    rans_put(
                        &mut st[i % nch],
                        &mut out,
                        freqs[c][sym as usize],
                        starts[c][sym as usize],
                    );
                }
                for x in st[..nch].iter().rev() {
                    out.push(*x as u16);
                    out.push((*x >> 16) as u16);
                }
            } else {
                let sb = sub_bounds_8(sh);
                let min_h = sh / 8;
                let mut st = [[RANS_L; 8]; 4];
                // まず端数行（min_h 行目を持つレーンだけ）をデコード順の逆で符号化。
                for lane in (0..8).rev() {
                    if sb[lane].1 - sb[lane].0 > min_h {
                        let sd = &subs[lane];
                        let row_base = min_h * cw * nch;
                        for x in (0..cw).rev() {
                            for ch_i in (0..nch).rev() {
                                let idx = row_base + x * nch + ch_i;
                                let sym = sd.syms[idx];
                                let c = ctx_of(sd, idx);
                                rans_put(
                                    &mut st[ch_i][lane],
                                    &mut out,
                                    freqs[c][sym as usize],
                                    starts[c][sym as usize],
                                );
                            }
                        }
                    }
                }
                // 続いて共通の `0..min_h` 行を 8 レーン同期の逆順で符号化。
                for ry in (0..min_h).rev() {
                    let row_base = ry * cw * nch;
                    for x in (0..cw).rev() {
                        let px_base = row_base + x * nch;
                        for ch_i in (0..nch).rev() {
                            let idx = px_base + ch_i;
                            for lane in (0..8).rev() {
                                let sd = &subs[lane];
                                let sym = sd.syms[idx];
                                let c = ctx_of(sd, idx);
                                rans_put(
                                    &mut st[ch_i][lane],
                                    &mut out,
                                    freqs[c][sym as usize],
                                    starts[c][sym as usize],
                                );
                            }
                        }
                    }
                }
                for ch_i in (0..nch).rev() {
                    for lane in (0..8).rev() {
                        let x = st[ch_i][lane];
                        out.push(x as u16);
                        out.push((x >> 16) as u16);
                    }
                }
            }
            out.reverse();
            out
        })
        .collect();

    let flags = if alpha { FLAG_ALPHA } else { 0 }
        | ((ctx_mode as u8) << CTX_SHIFT)
        | ((xform as u8) << COLOR_SHIFT)
        | if cropped { FLAG_CROP } else { 0 }
        | if lanes8 { FLAG_LANES8 } else { 0 };

    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.push(VERSION_V2);
    out.push(flags);
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.push(TILE_SHIFT_V2 as u8);
    out.push(nstrips as u8);
    out.extend_from_slice(&(tables.len() as u32).to_le_bytes());
    if cropped {
        for v in [cx as u32, cy as u32, cw as u32, ch as u32] {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    for s in &streams {
        out.extend_from_slice(&((s.len() * 2) as u32).to_le_bytes());
    }
    for pair in modes.chunks(2) {
        out.push(pair[0] | pair.get(1).copied().unwrap_or(0) << 4);
    }
    out.extend_from_slice(&tables);
    for s in &streams {
        for word in s {
            out.extend_from_slice(&word.to_le_bytes());
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------ デコーダ

/// 1 回の参照で記号・頻度・スロットオフセットを得るフラット復号表。
/// エントリ形式: `((freq - 1) << 20) | ((slot - start) << 8) | sym`（1 要素 4B、
/// `nctx * 4096` 要素の連続配列）。空文脈は 0（`freq=1, bias=0, sym=0`）で安全に埋まる。
struct Tables {
    entries: Vec<u32>,
}

impl Tables {
    #[inline(always)]
    fn get(&self, ctx: usize, slot: u32) -> u32 {
        self.entries[(ctx << PROB_BITS) | (slot as usize)]
    }

    #[cfg(test)]
    fn nctx(&self) -> usize {
        self.entries.len() >> PROB_BITS
    }
}

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl BitReader<'_> {
    fn bit(&mut self) -> Result<u32> {
        let byte = *self
            .data
            .get(self.pos >> 3)
            .context("NIMG: 頻度表が途中で終わっています")?;
        let b = (byte >> (self.pos & 7)) & 1;
        self.pos += 1;
        Ok(b as u32)
    }

    fn gamma(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            ensure!(zeros < 32, "NIMG: 頻度表の符号が不正です");
        }
        let mut low = 0u32;
        for i in 0..zeros {
            low |= self.bit()? << i;
        }
        Ok((1 << zeros) | low)
    }
}

fn parse_tables(data: &[u8], nctx: usize) -> Result<Tables> {
    let mut br = BitReader { data, pos: 0 };
    let mut entries = vec![0u32; nctx * PROB_SCALE as usize];
    for c in 0..nctx {
        let base = c << PROB_BITS;
        let nnz = br.gamma()? - 1;
        ensure!(nnz <= 256, "NIMG: 頻度表の記号数が不正です");
        let mut next_sym = 0u32;
        let mut start = 0u32;
        for _ in 0..nnz {
            let s = next_sym.saturating_add(br.gamma()? - 1);
            ensure!(s < 256, "NIMG: 頻度表の記号が範囲外です");
            let f = br.gamma()?;
            ensure!(f <= PROB_SCALE - start, "NIMG: 頻度の合計が範囲外です");
            let freq_sym = ((f - 1) << 20) | s;
            let slice = &mut entries[base + start as usize..base + (start + f) as usize];
            for (bias, slot) in slice.iter_mut().enumerate() {
                *slot = freq_sym | ((bias as u32) << 8);
            }
            start += f;
            next_sym = s + 1;
        }
        ensure!(
            nnz == 0 || start == PROB_SCALE,
            "NIMG: 頻度の合計が {PROB_SCALE} ではありません"
        );
    }
    ensure!(
        br.pos.div_ceil(8) == data.len(),
        "NIMG: 頻度表の長さが不正です"
    );
    Ok(Tables { entries })
}

struct Header<'a> {
    version: u8,
    width: u32,
    height: u32,
    crop_x: usize,
    crop_y: usize,
    crop_w: usize,
    crop_h: usize,
    alpha: bool,
    ctx_mode: CtxMode,
    xform: ColorXform,
    lanes8: bool,
    tile_shift: u32,
    modes: Vec<u8>,
    tables: Tables,
    streams: Vec<&'a [[u8; 2]]>,
    strips: Vec<(usize, usize)>,
}

fn take<'a>(data: &'a [u8], pos: &mut usize, len: usize) -> Result<&'a [u8]> {
    let end = pos
        .checked_add(len)
        .filter(|&e| e <= data.len())
        .context("NIMG: データが途中で終わっています")?;
    let s = &data[*pos..end];
    *pos = end;
    Ok(s)
}

fn parse(data: &[u8]) -> Result<Header<'_>> {
    ensure!(
        data.len() >= HEADER_LEN && data.starts_with(MAGIC),
        "NIMG ではありません"
    );
    let version = data[4];
    ensure!(
        version == VERSION_V1 || version == VERSION_V2,
        "NIMG: 非対応のバージョン {version}"
    );
    let flags = data[5];
    let alpha = flags & FLAG_ALPHA != 0;
    let (ctx_mode, xform, has_crop, lanes8) = if version == VERSION_V1 {
        ensure!(
            flags & !(FLAG_ALPHA | FLAG_V1_CTX) == 0,
            "NIMG: 未知のフラグ {flags:#x}"
        );
        let cm = if flags & FLAG_V1_CTX != 0 {
            CtxMode::Compact
        } else {
            CtxMode::None
        };
        (cm, ColorXform::SubtractGreen, false, false)
    } else {
        ensure!(flags & 0x80 == 0, "NIMG: 未知のフラグ {flags:#x}");
        let cm = match (flags & CTX_MASK) >> CTX_SHIFT {
            0 => CtxMode::None,
            1 => CtxMode::Compact,
            2 => CtxMode::Rich,
            v => anyhow::bail!("NIMG: 未知の文脈モード {v}"),
        };
        let xf = match (flags & COLOR_MASK) >> COLOR_SHIFT {
            0 => ColorXform::SubtractGreen,
            1 => ColorXform::YCoCgR8,
            2 => ColorXform::Identity,
            v => anyhow::bail!("NIMG: 未知の色変換 {v}"),
        };
        (cm, xf, flags & FLAG_CROP != 0, flags & FLAG_LANES8 != 0)
    };

    let u32_at = |o: usize| u32::from_le_bytes(data[o..o + 4].try_into().unwrap());
    let (width, height) = (u32_at(6), u32_at(10));
    checked_dims(width, height).map_err(anyhow::Error::msg)?;
    ensure!(width > 0 && height > 0, "NIMG: 画像サイズが 0 です");
    let tile_shift = data[14];
    ensure!(tile_shift <= MAX_TILE_SHIFT, "NIMG: タイルサイズが不正です");
    let nstrips = data[15] as usize;
    let tables_len = u32_at(16) as usize;
    let nch = if alpha { 4 } else { 3 };

    let mut pos = HEADER_LEN;
    let (crop_x, crop_y, crop_w, crop_h) = if has_crop {
        let cb = take(data, &mut pos, 16)?;
        let cx = u32::from_le_bytes(cb[0..4].try_into().unwrap());
        let cy = u32::from_le_bytes(cb[4..8].try_into().unwrap());
        let cw = u32::from_le_bytes(cb[8..12].try_into().unwrap());
        let ch = u32::from_le_bytes(cb[12..16].try_into().unwrap());
        if cw == 0 || ch == 0 {
            ensure!(
                cx == 0
                    && cy == 0
                    && cw == 0
                    && ch == 0
                    && nstrips == 0
                    && tables_len == 0
                    && !lanes8,
                "NIMG: 空クロップのヘッダが不正です"
            );
            ensure!(pos == data.len(), "NIMG: 末尾に余分なデータがあります");
            return Ok(Header {
                version,
                width,
                height,
                crop_x: 0,
                crop_y: 0,
                crop_w: 0,
                crop_h: 0,
                alpha,
                ctx_mode,
                xform,
                lanes8: false,
                tile_shift: tile_shift as u32,
                modes: Vec::new(),
                tables: Tables {
                    entries: Vec::new(),
                },
                streams: Vec::new(),
                strips: Vec::new(),
            });
        }
        ensure!(
            cx.checked_add(cw).is_some_and(|e| e <= width)
                && cy.checked_add(ch).is_some_and(|e| e <= height),
            "NIMG: クロップ領域が画像範囲外です"
        );
        (cx as usize, cy as usize, cw as usize, ch as usize)
    } else {
        (0, 0, width as usize, height as usize)
    };

    ensure!(
        (1..=MAX_STRIPS).contains(&nstrips) && nstrips <= crop_h,
        "NIMG: ストリップ数 {nstrips} は非対応"
    );
    let strips = strip_bounds(crop_h, nstrips);
    if lanes8 {
        ensure!(
            strips.iter().all(|&(y0, y1)| y1 - y0 >= 8),
            "NIMG: 8 レーンストリップの高さが不足しています"
        );
    }

    let lens: Vec<usize> = take(data, &mut pos, 4 * nstrips)?
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b) as usize)
        .collect();

    let tile = 1usize << tile_shift;
    let ntiles = crop_w.div_ceil(tile) * crop_h.div_ceil(tile);
    let max_mode = if version == VERSION_V1 {
        MODES_V1
    } else {
        MODES_V2
    };
    let mode_bytes = take(data, &mut pos, ntiles.div_ceil(2))?;
    let mut modes = Vec::with_capacity(ntiles);
    for i in 0..ntiles {
        let m = (mode_bytes[i / 2] >> ((i & 1) * 4)) & 0x0F;
        ensure!(m < max_mode, "NIMG: 予測モード {m} は非対応");
        modes.push(m);
    }
    if ntiles % 2 == 1 {
        ensure!(
            mode_bytes[ntiles / 2] >> 4 == 0,
            "NIMG: 予測モードの詰め物が不正です"
        );
    }

    let nctx = ctx_mode.table_count(version, alpha);
    let tables = parse_tables(take(data, &mut pos, tables_len)?, nctx)?;

    let min_stream_bytes = 4 * nch * if lanes8 { 8 } else { 1 };
    let mut streams = Vec::with_capacity(nstrips);
    for len in lens {
        ensure!(
            len % 2 == 0 && len >= min_stream_bytes,
            "NIMG: ストリームの長さが不正です"
        );
        streams.push(take(data, &mut pos, len)?.as_chunks::<2>().0);
    }
    ensure!(pos == data.len(), "NIMG: 末尾に余分なデータがあります");

    Ok(Header {
        version,
        width,
        height,
        crop_x,
        crop_y,
        crop_w,
        crop_h,
        alpha,
        ctx_mode,
        xform,
        lanes8,
        tile_shift: tile_shift as u32,
        modes,
        tables,
        streams,
        strips,
    })
}

/// rANS の入力語列。終端を越えた読み出しは 0 を返しつつ数え、ストリップ末尾で検出する。
struct Words<'a> {
    words: &'a [[u8; 2]],
    pos: usize,
}

impl Words<'_> {
    #[inline(always)]
    fn next(&mut self) -> u32 {
        let w = self
            .words
            .get(self.pos)
            .map_or(0, |b| u16::from_le_bytes(*b));
        self.pos += 1;
        w as u32
    }
}

#[inline(always)]
fn decode_sym_checked(x: &mut u32, tables: &Tables, ctx: usize, words: &mut Words) -> u8 {
    let e = tables.get(ctx, *x & PROB_MASK);
    let freq = (e >> 20) + 1;
    let bias = (e >> 8) & PROB_MASK;
    *x = freq * (*x >> PROB_BITS) + bias;
    if *x < RANS_L {
        *x = (*x << 16) | words.next();
    }
    e as u8
}

/// `words.pos + 1 <= words.words.len()` が呼び出し側で保証されるときの分岐なし復号。
#[inline(always)]
fn decode_sym_fast(x: &mut u32, tables: &Tables, ctx: usize, words: &mut Words) -> u8 {
    let e = tables.get(ctx, *x & PROB_MASK);
    let freq = (e >> 20) + 1;
    let bias = (e >> 8) & PROB_MASK;
    let next_x = freq * (*x >> PROB_BITS) + bias;
    let need = next_x < RANS_L;
    let w = u16::from_le_bytes(words.words[words.pos]) as u32;
    *x = if need { (next_x << 16) | w } else { next_x };
    words.pos += need as usize;
    e as u8
}

struct Strip1<'a, 'b> {
    hd: &'a Header<'b>,
    rows: &'a mut Rows,
    states: &'a mut [u32; 4],
    words: &'a mut Words<'b>,
    premul: bool,
}

/// 1 レーン（v1 または小画像の v2）の 1 行を復号する。
fn decode_row_1lane(y: usize, force_sub: bool, row_out: &mut [u8], ctx: &mut Strip1<'_, '_>) {
    let Strip1 {
        hd,
        rows,
        states,
        words,
        premul,
    } = ctx;
    let hd = *hd;
    let premul = *premul;
    let w = hd.crop_w;
    let tile = 1usize << hd.tile_shift;
    let ntx = w.div_ceil(tile);
    let ty = y >> hd.tile_shift;
    let alpha = hd.alpha;
    let xform = hd.xform;
    let ctx_mode = hd.ctx_mode;
    let v1_none = hd.version == VERSION_V1 && ctx_mode == CtxMode::None;
    let fixed_ctx = if v1_none {
        [CTX_G, CTX_R, CTX_B, CTX_A]
    } else {
        [0, 1, 2, 3]
    };
    let tables = &hd.tables;
    let mut s = **states;

    rows.start_row();
    let mut a2 = rows.prev[1];
    let mut err_a = [0u8; 3];
    let out_px = &mut row_out[hd.crop_x * 4..(hd.crop_x + w) * 4];

    for tx in 0..ntx {
        let x0 = tx * tile;
        let x1 = (x0 + tile).min(w);
        let m = if force_sub {
            0
        } else {
            hd.modes[ty * ntx + tx]
        };
        for x in x0..x1 {
            let (a, b, c, tr) = (
                rows.cur[x],
                rows.prev[x + 1],
                rows.prev[x],
                rows.prev[x + 2],
            );
            let eb = rows.prev_err[x + 1];
            let fast = words.pos + 4 <= words.words.len();

            let cg = match ctx_mode {
                CtxMode::None => fixed_ctx[0],
                CtxMode::Compact => {
                    g_ctx_compact(a[0] as i32, b[0] as i32, c[0] as i32, tr[0] as i32)
                }
                CtxMode::Rich => g_ctx_rich(
                    a[0] as i32,
                    b[0] as i32,
                    c[0] as i32,
                    tr[0] as i32,
                    err_a[0] as i32,
                    eb[0] as i32,
                ),
            };
            let sg = if fast {
                decode_sym_fast(&mut s[0], tables, cg, words)
            } else {
                decode_sym_checked(&mut s[0], tables, cg, words)
            };

            let cr = match ctx_mode {
                CtxMode::None => fixed_ctx[1],
                CtxMode::Compact => CTX_R + QR[sg as usize] as usize,
                CtxMode::Rich => chroma_ctx_rich(
                    RICH_R_BASE,
                    sg,
                    act3(a[1] as i32, b[1] as i32, c[1] as i32, tr[1] as i32)
                        + err_a[1] as i32
                        + eb[1] as i32,
                ),
            };
            let sr = if fast {
                decode_sym_fast(&mut s[1], tables, cr, words)
            } else {
                decode_sym_checked(&mut s[1], tables, cr, words)
            };

            let cb = match ctx_mode {
                CtxMode::None => fixed_ctx[2],
                CtxMode::Compact => CTX_B + QR[sg.max(sr) as usize] as usize,
                CtxMode::Rich => chroma_ctx_rich(
                    RICH_B_BASE,
                    sg.max(sr),
                    act3(a[2] as i32, b[2] as i32, c[2] as i32, tr[2] as i32)
                        + err_a[2] as i32
                        + eb[2] as i32,
                ),
            };
            let sb = if fast {
                decode_sym_fast(&mut s[2], tables, cb, words)
            } else {
                decode_sym_checked(&mut s[2], tables, cb, words)
            };

            let al = if alpha {
                let ca = match ctx_mode {
                    CtxMode::None => fixed_ctx[3],
                    CtxMode::Compact => CTX_A + a_ctx_offset(a[3] as i32, b[3] as i32, c[3] as i32),
                    CtxMode::Rich => {
                        RICH_A_BASE + a_ctx_offset(a[3] as i32, b[3] as i32, c[3] as i32)
                    }
                };
                let sa = if fast {
                    decode_sym_fast(&mut s[3], tables, ca, words)
                } else {
                    decode_sym_checked(&mut s[3], tables, ca, words)
                };
                (predict_v2(
                    m,
                    a[3] as i32,
                    b[3] as i32,
                    c[3] as i32,
                    tr[3] as i32,
                    a2[3] as i32,
                ) + unzigzag(sa))
                    & 255
            } else {
                255
            };

            let v0 = predict_v2(
                m,
                a[0] as i32,
                b[0] as i32,
                c[0] as i32,
                tr[0] as i32,
                a2[0] as i32,
            ) + unzigzag(sg);
            let v1 = predict_v2(
                m,
                a[1] as i32,
                b[1] as i32,
                c[1] as i32,
                tr[1] as i32,
                a2[1] as i32,
            ) + unzigzag(sr);
            let v2 = predict_v2(
                m,
                a[2] as i32,
                b[2] as i32,
                c[2] as i32,
                tr[2] as i32,
                a2[2] as i32,
            ) + unzigzag(sb);

            let (px, red, g, blue) = color_reconstruct(xform, v0, v1, v2, al);
            rows.cur[x + 1] = px;
            rows.cur_err[x + 1] = [sg, sr, sb];
            err_a = [sg, sr, sb];
            a2 = a;

            let o: &mut [u8; 4] = (&mut out_px[x * 4..x * 4 + 4]).try_into().unwrap();
            *o = if alpha && premul {
                [
                    premul_u8(red, al),
                    premul_u8(g, al),
                    premul_u8(blue, al),
                    al as u8,
                ]
            } else {
                [red as u8, g as u8, blue as u8, al as u8]
            };
        }
    }
    rows.end_row();
    **states = s;
}

/// 8 レーン同時復号用の SoA 行バッファ（`[i16; 8]` / `[u8; 8]` は 8 サブストリップの同一 x 座標）。
/// i32 配列の 1/2〜1/4 のフットプリントに抑え、rANS 復号表と L2 キャッシュを取り合わないようにする。
struct Rows8 {
    prev: [Vec<[i16; 8]>; 4],
    cur: [Vec<[i16; 8]>; 4],
    prev_err: [Vec<[u8; 8]>; 3],
    cur_err: [Vec<[u8; 8]>; 3],
}

impl Rows8 {
    fn new(w: usize, need_err: bool) -> Self {
        let elen = if need_err { w + 2 } else { 0 };
        Self {
            prev: std::array::from_fn(|_| vec![[0i16; 8]; w + 2]),
            cur: std::array::from_fn(|_| vec![[0i16; 8]; w + 2]),
            prev_err: std::array::from_fn(|_| vec![[0u8; 8]; elen]),
            cur_err: std::array::from_fn(|_| vec![[0u8; 8]; elen]),
        }
    }

    fn start_row(&mut self, w: usize) {
        for ch in 0..4 {
            let p = &mut self.prev[ch];
            p[0] = p[1];
            p[w + 1] = p[w];
            self.cur[ch][0] = p[1];
        }
    }

    fn end_row(&mut self) {
        for ch in 0..4 {
            std::mem::swap(&mut self.prev[ch], &mut self.cur[ch]);
        }
        for ch in 0..3 {
            std::mem::swap(&mut self.prev_err[ch], &mut self.cur_err[ch]);
        }
    }
}

struct Strip8<'a, 'b> {
    hd: &'a Header<'b>,
    rows: &'a mut Rows8,
    st: &'a mut [[u32; 8]; 4],
    words: &'a mut Words<'b>,
    premul: bool,
}

struct ScalarPrev8 {
    a2: [[i32; 8]; 4],
    err_a: [[i32; 8]; 3],
}

/// 8 レーンの 1 画素をスカラで処理する（非 AVX2 CPU、およびストリーム末尾 32 語未満の安全フォールバック）。
fn decode_pixel_8lanes_scalar(
    x: usize,
    modes: [u8; 8],
    prev: &mut ScalarPrev8,
    out_rows: &mut [&mut [u8]; 8],
    s: &mut Strip8<'_, '_>,
) {
    let Strip8 {
        hd,
        rows,
        st,
        words,
        premul,
    } = s;
    let hd = *hd;
    let premul = *premul;
    let a2 = &mut prev.a2;
    let err_a = &mut prev.err_a;
    let tables = &hd.tables;
    let alpha = hd.alpha;
    let ctx_mode = hd.ctx_mode;
    let xform = hd.xform;

    let a: [[i32; 8]; 4] = std::array::from_fn(|ch| rows.cur[ch][x].map(|v| v as i32));
    let b: [[i32; 8]; 4] = std::array::from_fn(|ch| rows.prev[ch][x + 1].map(|v| v as i32));
    let c: [[i32; 8]; 4] = std::array::from_fn(|ch| rows.prev[ch][x].map(|v| v as i32));
    let tr: [[i32; 8]; 4] = std::array::from_fn(|ch| rows.prev[ch][x + 2].map(|v| v as i32));
    let eb: [[i32; 8]; 3] = if ctx_mode == CtxMode::Rich {
        std::array::from_fn(|ch| rows.prev_err[ch][x + 1].map(|v| v as i32))
    } else {
        [[0; 8]; 3]
    };

    let mut sg = [0u8; 8];
    for lane in 0..8 {
        let ctx = match ctx_mode {
            CtxMode::None => 0,
            CtxMode::Compact => g_ctx_compact(a[0][lane], b[0][lane], c[0][lane], tr[0][lane]),
            CtxMode::Rich => g_ctx_rich(
                a[0][lane],
                b[0][lane],
                c[0][lane],
                tr[0][lane],
                err_a[0][lane],
                eb[0][lane],
            ),
        };
        sg[lane] = decode_sym_checked(&mut st[0][lane], tables, ctx, words);
    }

    let mut sr = [0u8; 8];
    for lane in 0..8 {
        let ctx = match ctx_mode {
            CtxMode::None => 1,
            CtxMode::Compact => CTX_R + QR[sg[lane] as usize] as usize,
            CtxMode::Rich => chroma_ctx_rich(
                RICH_R_BASE,
                sg[lane],
                act3(a[1][lane], b[1][lane], c[1][lane], tr[1][lane])
                    + err_a[1][lane]
                    + eb[1][lane],
            ),
        };
        sr[lane] = decode_sym_checked(&mut st[1][lane], tables, ctx, words);
    }

    let mut sb = [0u8; 8];
    for lane in 0..8 {
        let ctx = match ctx_mode {
            CtxMode::None => 2,
            CtxMode::Compact => CTX_B + QR[sg[lane].max(sr[lane]) as usize] as usize,
            CtxMode::Rich => chroma_ctx_rich(
                RICH_B_BASE,
                sg[lane].max(sr[lane]),
                act3(a[2][lane], b[2][lane], c[2][lane], tr[2][lane])
                    + err_a[2][lane]
                    + eb[2][lane],
            ),
        };
        sb[lane] = decode_sym_checked(&mut st[2][lane], tables, ctx, words);
    }

    let mut sa = [0u8; 8];
    if alpha {
        for lane in 0..8 {
            let ctx = match ctx_mode {
                CtxMode::None => 3,
                CtxMode::Compact => CTX_A + a_ctx_offset(a[3][lane], b[3][lane], c[3][lane]),
                CtxMode::Rich => RICH_A_BASE + a_ctx_offset(a[3][lane], b[3][lane], c[3][lane]),
            };
            sa[lane] = decode_sym_checked(&mut st[3][lane], tables, ctx, words);
        }
    }

    for lane in 0..8 {
        let m = modes[lane];
        let v0 = predict_v2(
            m,
            a[0][lane],
            b[0][lane],
            c[0][lane],
            tr[0][lane],
            a2[0][lane],
        ) + unzigzag(sg[lane]);
        let v1 = predict_v2(
            m,
            a[1][lane],
            b[1][lane],
            c[1][lane],
            tr[1][lane],
            a2[1][lane],
        ) + unzigzag(sr[lane]);
        let v2 = predict_v2(
            m,
            a[2][lane],
            b[2][lane],
            c[2][lane],
            tr[2][lane],
            a2[2][lane],
        ) + unzigzag(sb[lane]);
        let al = if alpha {
            (predict_v2(
                m,
                a[3][lane],
                b[3][lane],
                c[3][lane],
                tr[3][lane],
                a2[3][lane],
            ) + unzigzag(sa[lane]))
                & 255
        } else {
            255
        };
        let (px, red, g, blue) = color_reconstruct(xform, v0, v1, v2, al);
        for ch in 0..4 {
            rows.cur[ch][x + 1][lane] = px[ch];
            a2[ch][lane] = a[ch][lane];
        }
        if ctx_mode == CtxMode::Rich {
            rows.cur_err[0][x + 1][lane] = sg[lane];
            rows.cur_err[1][x + 1][lane] = sr[lane];
            rows.cur_err[2][x + 1][lane] = sb[lane];
            err_a[0][lane] = sg[lane] as i32;
            err_a[1][lane] = sr[lane] as i32;
            err_a[2][lane] = sb[lane] as i32;
        }

        let off = (hd.crop_x + x) * 4;
        let o: &mut [u8; 4] = (&mut out_rows[lane][off..off + 4]).try_into().unwrap();
        *o = if alpha && premul {
            [
                premul_u8(red, al),
                premul_u8(g, al),
                premul_u8(blue, al),
                al as u8,
            ]
        } else {
            [red as u8, g as u8, blue as u8, al as u8]
        };
    }
}

/// 8 レーン同期の 1 行をスカラで復号する。
fn decode_row_8lanes_scalar(
    ys: [usize; 8],
    force_sub: bool,
    out_rows: &mut [&mut [u8]; 8],
    s: &mut Strip8<'_, '_>,
) {
    let hd = s.hd;
    let w = hd.crop_w;
    let tile = 1usize << hd.tile_shift;
    let ntx = w.div_ceil(tile);
    s.rows.start_row(w);
    let mut prev = ScalarPrev8 {
        a2: std::array::from_fn(|ch| s.rows.prev[ch][1].map(|v| v as i32)),
        err_a: [[0i32; 8]; 3],
    };
    let tys: [usize; 8] = std::array::from_fn(|k| (ys[k] >> hd.tile_shift) * ntx);

    for tx in 0..ntx {
        let x0 = tx * tile;
        let x1 = (x0 + tile).min(w);
        let modes: [u8; 8] = if force_sub {
            [0; 8]
        } else {
            std::array::from_fn(|k| hd.modes[tys[k] + tx])
        };
        for x in x0..x1 {
            decode_pixel_8lanes_scalar(x, modes, &mut prev, out_rows, s);
        }
    }
    s.rows.end_row();
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::*;

    use super::{
        CTX_A, CTX_B, CTX_R, ColorXform, CtxMode, LIN_WEIGHTS, PROB_BITS, PROB_MASK, RICH_A_BASE,
        RICH_B_BASE, RICH_R_BASE, ScalarPrev8, Strip8, decode_pixel_8lanes_scalar,
    };

    const fn make_shuf_lut() -> [[u8; 16]; 16] {
        let mut lut = [[0x80u8; 16]; 16];
        let mut m = 0usize;
        while m < 16 {
            let mut k = 0u8;
            let mut lane = 0usize;
            while lane < 4 {
                if (m >> lane) & 1 != 0 {
                    lut[m][lane * 4] = k * 2;
                    lut[m][lane * 4 + 1] = k * 2 + 1;
                    k += 1;
                }
                lane += 1;
            }
            m += 1;
        }
        lut
    }

    const SHUF_LUT: [[u8; 16]; 16] = make_shuf_lut();
    const ADV_LUT: [usize; 16] = [0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2, 3, 3, 4];

    #[inline]
    #[target_feature(enable = "avx2")]
    fn load_i32x8(src: &[i32; 8]) -> __m256i {
        // SAFETY: `&[i32; 8]` は 32 バイトの有効参照、loadu はアライン不要。
        unsafe { _mm256_loadu_si256(src.as_ptr().cast()) }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn load_u32x8(src: &[u32; 8]) -> __m256i {
        // SAFETY: `&[u32; 8]` は 32 バイトの有効参照、loadu はアライン不要。
        unsafe { _mm256_loadu_si256(src.as_ptr().cast()) }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn store_u32x8(dst: &mut [u32; 8], v: __m256i) {
        // SAFETY: `&mut [u32; 8]` は 32 バイトの有効排他参照、storeu はアライン不要。
        unsafe { _mm256_storeu_si256(dst.as_mut_ptr().cast(), v) }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn load_i16x8(src: &[i16; 8]) -> __m256i {
        // SAFETY: `&[i16; 8]` は 16 バイトの有効参照、loadu はアライン不要。
        unsafe { _mm256_cvtepi16_epi32(_mm_loadu_si128(src.as_ptr().cast())) }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn store_i16x8(dst: &mut [i16; 8], v: __m256i) {
        let lo = _mm256_castsi256_si128(v);
        let hi = _mm256_extracti128_si256::<1>(v);
        let packed = _mm_packs_epi32(lo, hi);
        // SAFETY: `&mut [i16; 8]` は 16 バイトの有効排他参照、storeu はアライン不要。
        unsafe { _mm_storeu_si128(dst.as_mut_ptr().cast(), packed) }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn load_u8x8(src: &[u8; 8]) -> __m256i {
        // SAFETY: `&[u8; 8]` は 8 バイトの有効参照、loadl_epi64 はアライン不要。
        unsafe { _mm256_cvtepu8_epi32(_mm_loadl_epi64(src.as_ptr().cast())) }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn store_u8x8(dst: &mut [u8; 8], v: __m256i) {
        let lo = _mm256_castsi256_si128(v);
        let hi = _mm256_extracti128_si256::<1>(v);
        let p16 = _mm_packus_epi32(lo, hi);
        let p8 = _mm_packus_epi16(p16, p16);
        // SAFETY: `&mut [u8; 8]` は 8 バイトの有効排他参照、storel_epi64 はアライン不要。
        unsafe { _mm_storel_epi64(dst.as_mut_ptr().cast(), p8) }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn unzigzag_avx2(s: __m256i) -> __m256i {
        let one = _mm256_set1_epi32(1);
        let zero = _mm256_setzero_si256();
        let half = _mm256_srli_epi32::<1>(s);
        let neg = _mm256_sub_epi32(zero, _mm256_and_si256(s, one));
        _mm256_xor_si256(half, neg)
    }

    /// 8 レーン分の復号表エントリを独立スカラロードで引き、STLF ストール無しで `__m256i` に組む。
    ///
    /// # Safety
    /// `ctx` の各レーンは `0..nctx` であること（`tables_ptr` は `nctx * 4096` 要素以上）。
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn lookup_8_avx2(x: __m256i, ctx: __m256i, tables_ptr: *const u32) -> __m256i {
        let mask12 = _mm256_set1_epi32(PROB_MASK as i32);
        let slot = _mm256_and_si256(x, mask12);
        let idx_v = _mm256_or_si256(_mm256_slli_epi32::<{ PROB_BITS as i32 }>(ctx), slot);
        let mut idxs = [0u32; 8];
        store_u32x8(&mut idxs, idx_v);
        // SAFETY: 各レーンの `idx < nctx * 4096`。
        // `_mm256_setr_epi32` はレジスタ上でパックするため narrow-store → wide-load の STLF を起こさない。
        unsafe {
            _mm256_setr_epi32(
                *tables_ptr.add(idxs[0] as usize) as i32,
                *tables_ptr.add(idxs[1] as usize) as i32,
                *tables_ptr.add(idxs[2] as usize) as i32,
                *tables_ptr.add(idxs[3] as usize) as i32,
                *tables_ptr.add(idxs[4] as usize) as i32,
                *tables_ptr.add(idxs[5] as usize) as i32,
                *tables_ptr.add(idxs[6] as usize) as i32,
                *tables_ptr.add(idxs[7] as usize) as i32,
            )
        }
    }

    /// 取得済みエントリ `entry` で 8 レーン rANS 状態を更新し、分岐なし `pshufb` で正規化する。
    ///
    /// # Safety
    /// `*pos + 8 <= words.len()` であること（最大 8 語まで安全に先読みする）。
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn advance_8_avx2(x: &mut __m256i, entry: __m256i, words: &[[u8; 2]], pos: &mut usize) {
        let mask12 = _mm256_set1_epi32(PROB_MASK as i32);
        let one = _mm256_set1_epi32(1);
        let zero = _mm256_setzero_si256();

        let bias = _mm256_and_si256(_mm256_srli_epi32::<8>(entry), mask12);
        let freq = _mm256_add_epi32(_mm256_srli_epi32::<20>(entry), one);
        let nx = _mm256_add_epi32(
            _mm256_mullo_epi32(freq, _mm256_srli_epi32::<{ PROB_BITS as i32 }>(*x)),
            bias,
        );

        let need = _mm256_cmpeq_epi32(_mm256_srli_epi32::<16>(nx), zero);
        let mask = _mm256_movemask_ps(_mm256_castsi256_ps(need)) as usize;
        let m_lo = mask & 0xF;
        let m_hi = mask >> 4;
        // SAFETY: 呼び出し元の前提 `*pos + 8 <= words.len()` により、
        // 1 回目は `[*pos..*pos+4]`、2 回目は `[*pos+adv_lo..*pos+adv_lo+4]`（最大 `*pos+8`）で常に範囲内。
        let (w_lo, w_hi) = unsafe {
            let raw_lo = _mm_loadl_epi64(words.as_ptr().add(*pos).cast());
            let sh_lo = _mm_loadu_si128(SHUF_LUT.as_ptr().add(m_lo).cast());
            let w_lo = _mm_shuffle_epi8(raw_lo, sh_lo);
            *pos += ADV_LUT[m_lo];

            let raw_hi = _mm_loadl_epi64(words.as_ptr().add(*pos).cast());
            let sh_hi = _mm_loadu_si128(SHUF_LUT.as_ptr().add(m_hi).cast());
            let w_hi = _mm_shuffle_epi8(raw_hi, sh_hi);
            *pos += ADV_LUT[m_hi];
            (w_lo, w_hi)
        };
        let w = _mm256_set_m128i(w_hi, w_lo);
        let shifted = _mm256_or_si256(_mm256_slli_epi32::<16>(nx), w);
        *x = _mm256_blendv_epi8(nx, shifted, need);
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn bucket_cmp(v: __m256i, edges: &[i32]) -> __m256i {
        let mut b = _mm256_setzero_si256();
        for &e in edges {
            b = _mm256_sub_epi32(b, _mm256_cmpgt_epi32(v, _mm256_set1_epi32(e)));
        }
        b
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn act_avx2(a: __m256i, b: __m256i, c: __m256i, tr: __m256i) -> __m256i {
        let d1 = _mm256_abs_epi32(_mm256_sub_epi32(a, c));
        let d2 = _mm256_abs_epi32(_mm256_sub_epi32(b, c));
        let d3 = _mm256_abs_epi32(_mm256_sub_epi32(b, tr));
        _mm256_add_epi32(_mm256_add_epi32(d1, d2), d3)
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn a_ctx_offset_avx2(a: __m256i, b: __m256i, c: __m256i) -> __m256i {
        let eq = _mm256_and_si256(_mm256_cmpeq_epi32(a, b), _mm256_cmpeq_epi32(b, c));
        let is_255 = _mm256_and_si256(eq, _mm256_cmpeq_epi32(a, _mm256_set1_epi32(255)));
        let is_0 = _mm256_and_si256(eq, _mm256_cmpeq_epi32(a, _mm256_setzero_si256()));
        let two = _mm256_set1_epi32(2);
        let one = _mm256_set1_epi32(1);
        let r = _mm256_blendv_epi8(two, one, is_0);
        _mm256_andnot_si256(is_255, r)
    }

    struct TilePred {
        used: u16,
        wa: [i32; 8],
        wb: [i32; 8],
        wc: [i32; 8],
        wtr: [i32; 8],
        bias: [i32; 8],
        is_paeth: [i32; 8],
        is_med: [i32; 8],
        is_a2: [i32; 8],
    }

    impl TilePred {
        #[inline]
        fn new(modes: [u8; 8]) -> Self {
            let mut used = 0u16;
            let mut wa = [0i32; 8];
            let mut wb = [0i32; 8];
            let mut wc = [0i32; 8];
            let mut wtr = [0i32; 8];
            let mut bias = [0i32; 8];
            let mut is_paeth = [0i32; 8];
            let mut is_med = [0i32; 8];
            let mut is_a2 = [0i32; 8];
            for k in 0..8 {
                let m = modes[k] as usize;
                used |= 1u16 << m;
                let w = LIN_WEIGHTS[m];
                wa[k] = w[0];
                wb[k] = w[1];
                wc[k] = w[2];
                wtr[k] = w[3];
                bias[k] = w[4];
                if m == 3 {
                    is_paeth[k] = -1;
                } else if m == 4 {
                    is_med[k] = -1;
                } else if m == 15 {
                    is_a2[k] = -1;
                }
            }
            Self {
                used,
                wa,
                wb,
                wc,
                wtr,
                bias,
                is_paeth,
                is_med,
                is_a2,
            }
        }

        #[inline]
        #[target_feature(enable = "avx2")]
        fn predict(
            &self,
            a: __m256i,
            b: __m256i,
            c: __m256i,
            tr: __m256i,
            a2_src: &[i16; 8],
        ) -> __m256i {
            if self.used == (1 << 4) {
                let lo = _mm256_min_epi32(a, b);
                let hi = _mm256_max_epi32(a, b);
                let p = _mm256_sub_epi32(_mm256_add_epi32(a, b), c);
                return _mm256_min_epi32(_mm256_max_epi32(p, lo), hi);
            }
            if self.used == (1 << 0) {
                return a;
            }
            if self.used == (1 << 1) {
                return b;
            }
            if self.used == (1 << 2) {
                return _mm256_srai_epi32::<1>(_mm256_add_epi32(a, b));
            }

            let mut out = if (self.used & !((1 << 3) | (1 << 4) | (1 << 15))) != 0 {
                let s = _mm256_add_epi32(
                    _mm256_add_epi32(
                        _mm256_mullo_epi32(load_i32x8(&self.wa), a),
                        _mm256_mullo_epi32(load_i32x8(&self.wb), b),
                    ),
                    _mm256_add_epi32(
                        _mm256_mullo_epi32(load_i32x8(&self.wc), c),
                        _mm256_add_epi32(
                            _mm256_mullo_epi32(load_i32x8(&self.wtr), tr),
                            load_i32x8(&self.bias),
                        ),
                    ),
                );
                _mm256_srai_epi32::<2>(s)
            } else {
                _mm256_setzero_si256()
            };

            if (self.used & ((1 << 3) | (1 << 4))) != 0 {
                let p = _mm256_sub_epi32(_mm256_add_epi32(a, b), c);
                if (self.used & (1 << 4)) != 0 {
                    let lo = _mm256_min_epi32(a, b);
                    let hi = _mm256_max_epi32(a, b);
                    let med = _mm256_min_epi32(_mm256_max_epi32(p, lo), hi);
                    out = _mm256_blendv_epi8(out, med, load_i32x8(&self.is_med));
                }
                if (self.used & (1 << 3)) != 0 {
                    let zero = _mm256_setzero_si256();
                    let pa = _mm256_abs_epi32(_mm256_sub_epi32(p, a));
                    let pb = _mm256_abs_epi32(_mm256_sub_epi32(p, b));
                    let pc = _mm256_abs_epi32(_mm256_sub_epi32(p, c));
                    let pick_a = _mm256_and_si256(
                        _mm256_cmpeq_epi32(_mm256_cmpgt_epi32(pa, pb), zero),
                        _mm256_cmpeq_epi32(_mm256_cmpgt_epi32(pa, pc), zero),
                    );
                    let pick_b = _mm256_cmpeq_epi32(_mm256_cmpgt_epi32(pb, pc), zero);
                    let paeth = _mm256_blendv_epi8(_mm256_blendv_epi8(c, b, pick_b), a, pick_a);
                    out = _mm256_blendv_epi8(out, paeth, load_i32x8(&self.is_paeth));
                }
            }
            if (self.used & (1 << 15)) != 0 {
                out = _mm256_blendv_epi8(out, load_i16x8(a2_src), load_i32x8(&self.is_a2));
            }
            out
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn premul_avx2(v: __m256i, al: __m256i) -> __m256i {
        let p = _mm256_add_epi32(_mm256_mullo_epi32(v, al), _mm256_set1_epi32(128));
        _mm256_srli_epi32::<8>(_mm256_add_epi32(p, _mm256_srli_epi32::<8>(p)))
    }

    #[target_feature(enable = "avx2")]
    fn decode_row_8lanes_impl<const CTX: u8, const ALPHA: bool>(
        ys: [usize; 8],
        force_sub: bool,
        out_rows: &mut [&mut [u8]; 8],
        s: &mut Strip8<'_, '_>,
    ) {
        let Strip8 {
            hd,
            rows,
            st,
            words,
            premul,
        } = s;
        let hd = *hd;
        let premul = *premul;
        let w = hd.crop_w;
        let tile = 1usize << hd.tile_shift;
        let ntx = w.div_ceil(tile);
        let xform = hd.xform;
        let tables_ptr = hd.tables.entries.as_ptr();
        let tys: [usize; 8] = std::array::from_fn(|k| (ys[k] >> hd.tile_shift) * ntx);

        rows.start_row(w);
        if CTX == 2 {
            for err in &mut rows.cur_err {
                err[0] = [0; 8];
            }
        }

        let mut s0 = load_u32x8(&st[0]);
        let mut s1 = load_u32x8(&st[1]);
        let mut s2 = load_u32x8(&st[2]);
        let mut s3 = if ALPHA {
            load_u32x8(&st[3])
        } else {
            _mm256_setzero_si256()
        };

        let mask255 = _mm256_set1_epi32(255);
        let crop_off = hd.crop_x * 4;
        let mut out_ptrs: [*mut [u8; 4]; 8] = [std::ptr::null_mut(); 8];
        for lane in 0..8 {
            assert!(out_rows[lane].len() >= crop_off + w * 4);
            // SAFETY: 上の assert で `[crop_off..crop_off + w*4]` が範囲内であることを保証。
            out_ptrs[lane] = unsafe { out_rows[lane].as_mut_ptr().add(crop_off).cast::<[u8; 4]>() };
        }

        let ch_words = if ALPHA { 32 } else { 24 };

        for tx in 0..ntx {
            let x0 = tx * tile;
            let x1 = (x0 + tile).min(w);
            let modes: [u8; 8] = if force_sub {
                [0; 8]
            } else {
                std::array::from_fn(|k| hd.modes[tys[k] + tx])
            };
            let tpred = TilePred::new(modes);

            if words.words.len().saturating_sub(words.pos) < (x1 - x0) * ch_words {
                store_u32x8(&mut st[0], s0);
                store_u32x8(&mut st[1], s1);
                store_u32x8(&mut st[2], s2);
                if ALPHA {
                    store_u32x8(&mut st[3], s3);
                }
                let mut prev = ScalarPrev8 {
                    a2: std::array::from_fn(|ch| {
                        rows.cur[ch][x0.saturating_sub(1)].map(|v| v as i32)
                    }),
                    err_a: if CTX == 2 {
                        std::array::from_fn(|ch| rows.cur_err[ch][x0].map(|v| v as i32))
                    } else {
                        [[0; 8]; 3]
                    },
                };
                let mut fb = Strip8 {
                    hd,
                    rows,
                    st,
                    words,
                    premul,
                };
                for xr in x0..x1 {
                    decode_pixel_8lanes_scalar(xr, modes, &mut prev, out_rows, &mut fb);
                }
                for tx2 in (tx + 1)..ntx {
                    let nx0 = tx2 * tile;
                    let nx1 = (nx0 + tile).min(w);
                    let nm: [u8; 8] = if force_sub {
                        [0; 8]
                    } else {
                        std::array::from_fn(|k| hd.modes[tys[k] + tx2])
                    };
                    for xr in nx0..nx1 {
                        decode_pixel_8lanes_scalar(xr, nm, &mut prev, out_rows, &mut fb);
                    }
                }
                fb.rows.end_row();
                return;
            }

            for x in x0..x1 {
                let x_a2 = x.saturating_sub(1);

                // G と A のテーブル参照を先行発行（A は G/R/B 非依存）。
                let ag = load_i16x8(&rows.cur[0][x]);
                let cg_n = load_i16x8(&rows.prev[0][x]);
                let bg = load_i16x8(&rows.prev[0][x + 1]);
                let trg = load_i16x8(&rows.prev[0][x + 2]);
                let cg = if CTX == 0 {
                    _mm256_setzero_si256()
                } else if CTX == 1 {
                    bucket_cmp(act_avx2(ag, bg, cg_n, trg), &[0, 2, 6, 14, 30])
                } else {
                    let ea = load_u8x8(&rows.cur_err[0][x]);
                    let eb = load_u8x8(&rows.prev_err[0][x + 1]);
                    let act =
                        _mm256_add_epi32(act_avx2(ag, bg, cg_n, trg), _mm256_add_epi32(ea, eb));
                    bucket_cmp(act, &[0, 2, 5, 10, 18, 32, 64])
                };
                // SAFETY: `cg` は bucket_cmp / 0 により必ず `0..nctx` の範囲内。
                let eg = unsafe { lookup_8_avx2(s0, cg, tables_ptr) };
                let pred0 = tpred.predict(ag, bg, cg_n, trg, &rows.cur[0][x_a2]);

                let (ea_ent, pred3) = if ALPHA {
                    let aa = load_i16x8(&rows.cur[3][x]);
                    let ca_n = load_i16x8(&rows.prev[3][x]);
                    let ba = load_i16x8(&rows.prev[3][x + 1]);
                    let tra = load_i16x8(&rows.prev[3][x + 2]);
                    let ca = if CTX == 0 {
                        _mm256_set1_epi32(3)
                    } else if CTX == 1 {
                        _mm256_add_epi32(
                            _mm256_set1_epi32(CTX_A as i32),
                            a_ctx_offset_avx2(aa, ba, ca_n),
                        )
                    } else {
                        _mm256_add_epi32(
                            _mm256_set1_epi32(RICH_A_BASE as i32),
                            a_ctx_offset_avx2(aa, ba, ca_n),
                        )
                    };
                    // SAFETY: `ALPHA == true` かつ `a_ctx_offset_avx2 ∈ 0..3` なので `ca < nctx`。
                    let ea_ent = unsafe { lookup_8_avx2(s3, ca, tables_ptr) };
                    let pred3 = tpred.predict(aa, ba, ca_n, tra, &rows.cur[3][x_a2]);
                    (ea_ent, pred3)
                } else {
                    (_mm256_setzero_si256(), _mm256_setzero_si256())
                };

                let sg = _mm256_and_si256(eg, mask255);
                let v0 = _mm256_add_epi32(pred0, unzigzag_avx2(sg));
                if CTX == 2 {
                    store_u8x8(&mut rows.cur_err[0][x + 1], sg);
                }

                // R: sg 確定直後に参照を発行し、G の rANS 更新を進める。
                let ar = load_i16x8(&rows.cur[1][x]);
                let cr_n = load_i16x8(&rows.prev[1][x]);
                let br = load_i16x8(&rows.prev[1][x + 1]);
                let trr = load_i16x8(&rows.prev[1][x + 2]);
                let cr = if CTX == 0 {
                    _mm256_set1_epi32(1)
                } else if CTX == 1 {
                    _mm256_add_epi32(
                        _mm256_set1_epi32(CTX_R as i32),
                        bucket_cmp(sg, &[0, 2, 6, 14]),
                    )
                } else {
                    let ea = load_u8x8(&rows.cur_err[1][x]);
                    let eb = load_u8x8(&rows.prev_err[1][x + 1]);
                    let act =
                        _mm256_add_epi32(act_avx2(ar, br, cr_n, trr), _mm256_add_epi32(ea, eb));
                    let qr = bucket_cmp(sg, &[0, 3, 10]);
                    let qa = bucket_cmp(act, &[4, 16]);
                    let qr3 = _mm256_add_epi32(qr, _mm256_slli_epi32::<1>(qr));
                    _mm256_add_epi32(
                        _mm256_set1_epi32(RICH_R_BASE as i32),
                        _mm256_add_epi32(qr3, qa),
                    )
                };
                // SAFETY: `cr < nctx`、タイル先頭で `(x1 - x0) * ch_words` の残語数を確認済み。
                let er = unsafe { lookup_8_avx2(s1, cr, tables_ptr) };
                // SAFETY: 同上（G -> R -> B -> A の順で各最大 8 語）。
                unsafe { advance_8_avx2(&mut s0, eg, words.words, &mut words.pos) };
                let pred1 = tpred.predict(ar, br, cr_n, trr, &rows.cur[1][x_a2]);

                let sr = _mm256_and_si256(er, mask255);
                let v1 = _mm256_add_epi32(pred1, unzigzag_avx2(sr));
                if CTX == 2 {
                    store_u8x8(&mut rows.cur_err[1][x + 1], sr);
                }

                // B: sr 確定直後に参照を発行し、R の rANS 更新を進める。
                let ab = load_i16x8(&rows.cur[2][x]);
                let cb_n = load_i16x8(&rows.prev[2][x]);
                let bb = load_i16x8(&rows.prev[2][x + 1]);
                let trb = load_i16x8(&rows.prev[2][x + 2]);
                let cb = if CTX == 0 {
                    _mm256_set1_epi32(2)
                } else if CTX == 1 {
                    let mx = _mm256_max_epi32(sg, sr);
                    _mm256_add_epi32(
                        _mm256_set1_epi32(CTX_B as i32),
                        bucket_cmp(mx, &[0, 2, 6, 14]),
                    )
                } else {
                    let ea = load_u8x8(&rows.cur_err[2][x]);
                    let eb = load_u8x8(&rows.prev_err[2][x + 1]);
                    let act =
                        _mm256_add_epi32(act_avx2(ab, bb, cb_n, trb), _mm256_add_epi32(ea, eb));
                    let mx = _mm256_max_epi32(sg, sr);
                    let qb = bucket_cmp(mx, &[0, 3, 10]);
                    let qa = bucket_cmp(act, &[4, 16]);
                    let qb3 = _mm256_add_epi32(qb, _mm256_slli_epi32::<1>(qb));
                    _mm256_add_epi32(
                        _mm256_set1_epi32(RICH_B_BASE as i32),
                        _mm256_add_epi32(qb3, qa),
                    )
                };
                // SAFETY: `cb < nctx`、タイル先頭で残語数を確認済み。
                let eb_ent = unsafe { lookup_8_avx2(s2, cb, tables_ptr) };
                // SAFETY: 同上。
                unsafe { advance_8_avx2(&mut s1, er, words.words, &mut words.pos) };
                let pred2 = tpred.predict(ab, bb, cb_n, trb, &rows.cur[2][x_a2]);

                let sb = _mm256_and_si256(eb_ent, mask255);
                let v2 = _mm256_add_epi32(pred2, unzigzag_avx2(sb));
                if CTX == 2 {
                    store_u8x8(&mut rows.cur_err[2][x + 1], sb);
                }
                // SAFETY: タイル先頭で残語数を確認済み。
                unsafe { advance_8_avx2(&mut s2, eb_ent, words.words, &mut words.pos) };

                // A の rANS 更新と復元。
                let al = if ALPHA {
                    let sa = _mm256_and_si256(ea_ent, mask255);
                    // SAFETY: タイル先頭で残語数を確認済み。
                    unsafe { advance_8_avx2(&mut s3, ea_ent, words.words, &mut words.pos) };
                    let al = _mm256_and_si256(_mm256_add_epi32(pred3, unzigzag_avx2(sa)), mask255);
                    store_i16x8(&mut rows.cur[3][x + 1], al);
                    al
                } else {
                    mask255
                };

                // 逆色変換 + cur 更新。
                let (n0, n1, n2, red, g, blue) = match xform {
                    ColorXform::SubtractGreen => {
                        let g = _mm256_and_si256(v0, mask255);
                        let red = _mm256_and_si256(
                            _mm256_add_epi32(g, _mm256_and_si256(v1, mask255)),
                            mask255,
                        );
                        let blue = _mm256_and_si256(
                            _mm256_add_epi32(g, _mm256_and_si256(v2, mask255)),
                            mask255,
                        );
                        (
                            g,
                            _mm256_sub_epi32(red, g),
                            _mm256_sub_epi32(blue, g),
                            red,
                            g,
                            blue,
                        )
                    }
                    ColorXform::YCoCgR8 => {
                        let y = _mm256_and_si256(v0, mask255);
                        let co = _mm256_srai_epi32::<24>(_mm256_slli_epi32::<24>(v1));
                        let cg = _mm256_srai_epi32::<24>(_mm256_slli_epi32::<24>(v2));
                        let t = _mm256_and_si256(
                            _mm256_sub_epi32(y, _mm256_srai_epi32::<1>(cg)),
                            mask255,
                        );
                        let g = _mm256_and_si256(_mm256_add_epi32(t, cg), mask255);
                        let blue = _mm256_and_si256(
                            _mm256_sub_epi32(t, _mm256_srai_epi32::<1>(co)),
                            mask255,
                        );
                        let red = _mm256_and_si256(_mm256_add_epi32(blue, co), mask255);
                        (y, co, cg, red, g, blue)
                    }
                    ColorXform::Identity => {
                        let g = _mm256_and_si256(v0, mask255);
                        let red = _mm256_and_si256(v1, mask255);
                        let blue = _mm256_and_si256(v2, mask255);
                        (g, red, blue, red, g, blue)
                    }
                };

                store_i16x8(&mut rows.cur[0][x + 1], n0);
                store_i16x8(&mut rows.cur[1][x + 1], n1);
                store_i16x8(&mut rows.cur[2][x + 1], n2);

                let (or, og, ob) = if ALPHA && premul {
                    (
                        premul_avx2(red, al),
                        premul_avx2(g, al),
                        premul_avx2(blue, al),
                    )
                } else {
                    (red, g, blue)
                };
                let packed = _mm256_or_si256(
                    _mm256_or_si256(or, _mm256_slli_epi32::<8>(og)),
                    _mm256_or_si256(_mm256_slli_epi32::<16>(ob), _mm256_slli_epi32::<24>(al)),
                );
                let mut px = [0u32; 8];
                store_u32x8(&mut px, packed);
                // SAFETY: `out_ptrs[lane].add(x)` は `x < x1 <= w` で、先頭の assert により範囲内。
                unsafe {
                    *out_ptrs[0].add(x) = px[0].to_le_bytes();
                    *out_ptrs[1].add(x) = px[1].to_le_bytes();
                    *out_ptrs[2].add(x) = px[2].to_le_bytes();
                    *out_ptrs[3].add(x) = px[3].to_le_bytes();
                    *out_ptrs[4].add(x) = px[4].to_le_bytes();
                    *out_ptrs[5].add(x) = px[5].to_le_bytes();
                    *out_ptrs[6].add(x) = px[6].to_le_bytes();
                    *out_ptrs[7].add(x) = px[7].to_le_bytes();
                }
            }
        }

        store_u32x8(&mut st[0], s0);
        store_u32x8(&mut st[1], s1);
        store_u32x8(&mut st[2], s2);
        if ALPHA {
            store_u32x8(&mut st[3], s3);
        }
        rows.end_row();
    }

    /// 8 レーン同期の 1 行を AVX2 で復号する。
    #[target_feature(enable = "avx2")]
    pub(super) fn decode_row_8lanes(
        ys: [usize; 8],
        force_sub: bool,
        out_rows: &mut [&mut [u8]; 8],
        s: &mut Strip8<'_, '_>,
    ) {
        match (s.hd.ctx_mode, s.hd.alpha) {
            (CtxMode::None, false) => {
                decode_row_8lanes_impl::<0, false>(ys, force_sub, out_rows, s)
            }
            (CtxMode::None, true) => decode_row_8lanes_impl::<0, true>(ys, force_sub, out_rows, s),
            (CtxMode::Compact, false) => {
                decode_row_8lanes_impl::<1, false>(ys, force_sub, out_rows, s)
            }
            (CtxMode::Compact, true) => {
                decode_row_8lanes_impl::<1, true>(ys, force_sub, out_rows, s)
            }
            (CtxMode::Rich, false) => {
                decode_row_8lanes_impl::<2, false>(ys, force_sub, out_rows, s)
            }
            (CtxMode::Rich, true) => decode_row_8lanes_impl::<2, true>(ys, force_sub, out_rows, s),
        }
    }
}

/// ストリップ `si` を `out`（そのストリップの行だけ、全幅 `hd.width * 4` 単位）へ復号する。
fn decode_strip(
    hd: &Header,
    si: usize,
    out: &mut [u8],
    premul: bool,
    allow_avx2: bool,
) -> Result<()> {
    let row_bytes = hd.width as usize * 4;
    let (y0, y1) = hd.strips[si];
    let sh = y1 - y0;
    let nch = if hd.alpha { 4 } else { 3 };
    let mut words = Words {
        words: hd.streams[si],
        pos: 0,
    };

    if !hd.lanes8 {
        let mut states = [0u32; 4];
        for x in &mut states[..nch] {
            *x = (words.next() << 16) | words.next();
        }
        let mut rows = Rows::new(hd.crop_w);
        let mut ctx = Strip1 {
            hd,
            rows: &mut rows,
            states: &mut states,
            words: &mut words,
            premul,
        };
        for (y, row_out) in (y0..y1).zip(out.chunks_exact_mut(row_bytes)) {
            let force_sub = hd.version == VERSION_V2 && y == y0;
            decode_row_1lane(y, force_sub, row_out, &mut ctx);
        }
        ensure!(
            words.pos == words.words.len(),
            "NIMG: ストリーム {si} の長さが復号結果と一致しません"
        );
        ensure!(
            states[..nch].iter().all(|&x| x == RANS_L),
            "NIMG: ストリーム {si} が破損しています"
        );
        return Ok(());
    }

    let mut st = [[0u32; 8]; 4];
    for ch in &mut st[..nch] {
        for x in ch.iter_mut() {
            *x = (words.next() << 16) | words.next();
        }
    }

    let sb = sub_bounds_8(sh);
    let min_h = sh / 8;
    let mut rows8 = Rows8::new(hd.crop_w, hd.ctx_mode == CtxMode::Rich);

    let mut sub_iters: [std::slice::ChunksExactMut<'_, u8>; 8] = {
        let mut rest = out;
        let mut arr: [Option<std::slice::ChunksExactMut<'_, u8>>; 8] = Default::default();
        for (lane, &(a, b)) in sb.iter().enumerate() {
            let (chunk, r) = rest.split_at_mut((b - a) * row_bytes);
            arr[lane] = Some(chunk.chunks_exact_mut(row_bytes));
            rest = r;
        }
        arr.map(|o| o.unwrap())
    };

    #[cfg(target_arch = "x86_64")]
    let use_avx2 = allow_avx2 && is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let _ = allow_avx2;

    {
        let mut s8 = Strip8 {
            hd,
            rows: &mut rows8,
            st: &mut st,
            words: &mut words,
            premul,
        };
        for ry in 0..min_h {
            let ys: [usize; 8] = std::array::from_fn(|k| y0 + sb[k].0 + ry);
            let force_sub = ry == 0;
            let mut out_rows: [&mut [u8]; 8] =
                std::array::from_fn(|k| sub_iters[k].next().unwrap());
            #[cfg(target_arch = "x86_64")]
            if use_avx2 {
                // SAFETY: `use_avx2` で `is_x86_feature_detected!("avx2")` を確認済み。
                unsafe {
                    avx2::decode_row_8lanes(ys, force_sub, &mut out_rows, &mut s8);
                }
                continue;
            }
            decode_row_8lanes_scalar(ys, force_sub, &mut out_rows, &mut s8);
        }
    }

    // 端数行（sh % 8 != 0 のとき、高さが min_h + 1 のレーンだけ 1 行残る）。
    if sh % 8 != 0 {
        let mut rows1 = Rows::new(hd.crop_w);
        for (lane, &(a, b)) in sb.iter().enumerate() {
            if b - a > min_h {
                for x in 1..=hd.crop_w {
                    rows1.prev[x] = [
                        rows8.prev[0][x][lane],
                        rows8.prev[1][x][lane],
                        rows8.prev[2][x][lane],
                        rows8.prev[3][x][lane],
                    ];
                    if hd.ctx_mode == CtxMode::Rich {
                        rows1.prev_err[x] = [
                            rows8.prev_err[0][x][lane],
                            rows8.prev_err[1][x][lane],
                            rows8.prev_err[2][x][lane],
                        ];
                    }
                }
                let mut lane_st = [st[0][lane], st[1][lane], st[2][lane], st[3][lane]];
                let row_out = sub_iters[lane].next().unwrap();
                let mut ctx = Strip1 {
                    hd,
                    rows: &mut rows1,
                    states: &mut lane_st,
                    words: &mut words,
                    premul,
                };
                decode_row_1lane(y0 + a + min_h, false, row_out, &mut ctx);
                for ch in 0..4 {
                    st[ch][lane] = lane_st[ch];
                }
            }
        }
    }

    ensure!(
        words.pos == words.words.len(),
        "NIMG: ストリーム {si} の長さが復号結果と一致しません"
    );
    ensure!(
        st[..nch].iter().all(|ch| ch.iter().all(|&x| x == RANS_L)),
        "NIMG: ストリーム {si} が破損しています"
    );
    Ok(())
}

fn decode_into(hd: &Header, out: &mut [u8], premul: bool, allow_avx2: bool) -> Result<()> {
    if hd.crop_w == 0 || hd.crop_h == 0 {
        return Ok(());
    }
    let row_bytes = hd.width as usize * 4;
    let active = &mut out[hd.crop_y * row_bytes..(hd.crop_y + hd.crop_h) * row_bytes];
    let mut chunks = Vec::with_capacity(hd.strips.len());
    let mut rest = active;
    for &(y0, y1) in &hd.strips {
        let (chunk, r) = rest.split_at_mut((y1 - y0) * row_bytes);
        chunks.push(chunk);
        rest = r;
    }
    let pixels = hd.crop_w * hd.crop_h;
    if chunks.len() == 1 || pixels < PARALLEL_MIN_PIXELS {
        for (si, chunk) in chunks.into_iter().enumerate() {
            decode_strip(hd, si, chunk, premul, allow_avx2)?;
        }
        return Ok(());
    }
    let jobs: Vec<Mutex<(&mut [u8], Result<()>)>> = chunks
        .into_iter()
        .map(|c| Mutex::new((c, Ok(()))))
        .collect();
    super::pool::for_each(jobs.len(), |si| {
        let mut job = jobs[si].lock().unwrap_or_else(|e| e.into_inner());
        let (chunk, res) = &mut *job;
        *res = decode_strip(hd, si, chunk, premul, allow_avx2);
    });
    for job in jobs {
        job.into_inner().unwrap_or_else(|e| e.into_inner()).1?;
    }
    Ok(())
}

fn alloc_rgba(width: u32, height: u32) -> Result<Vec<u8>> {
    let bytes = checked_dims(width, height).map_err(anyhow::Error::msg)?;
    let mut v = Vec::new();
    v.try_reserve_exact(bytes)
        .map_err(|_| anyhow::anyhow!("NIMG: 画像のメモリを確保できません: {width}x{height}"))?;
    v.resize(bytes, 0);
    Ok(v)
}

/// `data` が NIMG のマジックで始まるか。
pub fn is_nimg(data: &[u8]) -> bool {
    data.starts_with(MAGIC)
}

/// straight RGBA8 へ復号する。
pub fn decode_rgba(data: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let hd = parse(data)?;
    let mut rgba = alloc_rgba(hd.width, hd.height)?;
    decode_into(&hd, &mut rgba, false, true)?;
    Ok((hd.width, hd.height, rgba))
}

/// プリマルチプライ済みの `Pixmap` へ直接復号する（straight 経由の再走査なし）。
/// 結果は `Pixmap::from_rgba_straight(decode_rgba(..))` と一致する。
pub fn decode_pixmap(data: &[u8]) -> Result<Pixmap> {
    let hd = parse(data)?;
    let mut pm = Pixmap::try_new(hd.width, hd.height).map_err(anyhow::Error::msg)?;
    decode_into(&hd, &mut pm.data, true, true)?;
    Ok(pm)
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

    /// 滑らかな勾配 + ノイズ + 平坦領域が混ざった画像。`alpha` なら透明/半透明/不透明を含む。
    fn test_image(w: u32, h: u32, alpha: bool, seed: u64) -> Vec<u8> {
        let mut s = seed;
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let noise = (lcg(&mut s) % 9) as i32 - 4;
                let flat = (x / 16 + y / 16) % 3 == 0;
                let base = |k: u32| {
                    if flat {
                        (k * 40) as i32
                    } else {
                        ((x * (k + 1) + y * (3 - k)) % 256) as i32 + noise
                    }
                };
                let a = if !alpha {
                    255
                } else if x % 7 == 0 {
                    0
                } else if y % 5 == 0 {
                    (x * 255 / w.max(1)) as u8
                } else {
                    255
                };
                v.extend_from_slice(&[
                    base(0).clamp(0, 255) as u8,
                    base(1).clamp(0, 255) as u8,
                    base(2).clamp(0, 255) as u8,
                    a,
                ]);
            }
        }
        v
    }

    /// 既存 NIMG v1 後方互換テスト用の v1 エンコーダ（旧フォーマット仕様そのまま）。
    fn encode_v1_compat(
        width: u32,
        height: u32,
        rgba: &[u8],
        strips: usize,
        ctx_on: bool,
    ) -> Vec<u8> {
        let (w, h) = (width as usize, height as usize);
        let (pixels, _) = rgba.as_chunks::<4>();
        let alpha = pixels.iter().any(|p| p[3] != 255);
        let nch = if alpha { 4 } else { 3 };
        let plane: Vec<Px> = pixels
            .iter()
            .map(|&p| color_forward(ColorXform::SubtractGreen, p))
            .collect();
        let bounds = strip_bounds(h, strips.clamp(1, MAX_STRIPS).min(h));
        let tile_shift = 5u32;
        let ntx = w.div_ceil(1 << tile_shift);
        let nty = h.div_ceil(1 << tile_shift);
        let modes = vec![4u8; ntx * nty]; // MED
        let mut rows = Rows::new(w);
        let mut strip_syms = Vec::new();
        let mut hist = vec![[0u32; 256]; NCTX_COMPACT];
        let fixed_ctx = [CTX_G, CTX_R, CTX_B, CTX_A];
        for &(y0, y1) in &bounds {
            let mut syms = Vec::new();
            let mut ctxs = Vec::new();
            rows.start_strip();
            for y in y0..y1 {
                rows.start_row();
                for x in 0..w {
                    let (a, b, c, tr) = (
                        rows.cur[x],
                        rows.prev[x + 1],
                        rows.prev[x],
                        rows.prev[x + 2],
                    );
                    let v = plane[y * w + x];
                    let res = |ch: usize| {
                        zigzag(
                            v[ch] as i32
                                - predict_v2(
                                    4,
                                    a[ch] as i32,
                                    b[ch] as i32,
                                    c[ch] as i32,
                                    tr[ch] as i32,
                                    0,
                                ),
                        )
                    };
                    let (sg, sr, sb) = (res(0), res(1), res(2));
                    let cs = if ctx_on {
                        [
                            g_ctx_compact(a[0] as i32, b[0] as i32, c[0] as i32, tr[0] as i32)
                                as u8,
                            (CTX_R + QR[sg as usize] as usize) as u8,
                            (CTX_B + QR[sg.max(sr) as usize] as usize) as u8,
                        ]
                    } else {
                        [fixed_ctx[0] as u8, fixed_ctx[1] as u8, fixed_ctx[2] as u8]
                    };
                    for (&sym, &ct) in [sg, sr, sb].iter().zip(&cs) {
                        syms.push(sym);
                        ctxs.push(ct);
                        hist[ct as usize][sym as usize] += 1;
                    }
                    if alpha {
                        let sa = res(3);
                        let ca = if ctx_on {
                            (CTX_A + a_ctx_offset(a[3] as i32, b[3] as i32, c[3] as i32)) as u8
                        } else {
                            fixed_ctx[3] as u8
                        };
                        syms.push(sa);
                        ctxs.push(ca);
                        hist[ca as usize][sa as usize] += 1;
                    }
                    rows.cur[x + 1] = v;
                }
                rows.end_row();
            }
            strip_syms.push((syms, ctxs));
        }
        let freqs: Vec<[u32; 256]> = hist.iter().map(normalize).collect();
        let starts = build_starts(&freqs);
        let tables = encode_tables(&freqs);
        let streams: Vec<Vec<u16>> = strip_syms
            .iter()
            .map(|(syms, ctxs)| {
                let mut st = [RANS_L; 4];
                let mut out = Vec::new();
                for (i, (&sym, &c)) in syms.iter().zip(ctxs).enumerate().rev() {
                    rans_put(
                        &mut st[i % nch],
                        &mut out,
                        freqs[c as usize][sym as usize],
                        starts[c as usize][sym as usize],
                    );
                }
                for x in st[..nch].iter().rev() {
                    out.push(*x as u16);
                    out.push((*x >> 16) as u16);
                }
                out.reverse();
                out
            })
            .collect();
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.push(VERSION_V1);
        out.push(if alpha { FLAG_ALPHA } else { 0 } | if ctx_on { FLAG_V1_CTX } else { 0 });
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.push(tile_shift as u8);
        out.push(bounds.len() as u8);
        out.extend_from_slice(&(tables.len() as u32).to_le_bytes());
        for s in &streams {
            out.extend_from_slice(&((s.len() * 2) as u32).to_le_bytes());
        }
        for pair in modes.chunks(2) {
            out.push(pair[0] | pair.get(1).copied().unwrap_or(0) << 4);
        }
        out.extend_from_slice(&tables);
        for s in &streams {
            for word in s {
                out.extend_from_slice(&word.to_le_bytes());
            }
        }
        out
    }

    fn check_roundtrip(w: u32, h: u32, rgba: &[u8], strips: usize) -> Vec<u8> {
        let enc = encode(w, h, rgba, strips).unwrap();
        assert!(is_nimg(&enc));
        let (dw, dh, dec) = decode_rgba(&enc).unwrap();
        assert_eq!((dw, dh), (w, h));
        assert!(
            dec == rgba,
            "straight RGBA が一致しない ({w}x{h}, strips={strips})"
        );
        let pm = decode_pixmap(&enc).unwrap();
        assert!(
            pm == Pixmap::from_rgba_straight(w, h, rgba),
            "プリマルチプライ結果が Pixmap::from_rgba_straight と一致しない ({w}x{h})"
        );
        // AVX2 とスカラの完全一致検証。
        let hd = parse(&enc).unwrap();
        let mut scalar_rgba = vec![0u8; rgba.len()];
        decode_into(&hd, &mut scalar_rgba, false, false).unwrap();
        assert!(
            scalar_rgba == rgba,
            "scalar straight RGBA が一致しない ({w}x{h})"
        );
        let mut scalar_pm = vec![0u8; rgba.len()];
        decode_into(&hd, &mut scalar_pm, true, false).unwrap();
        assert!(
            scalar_pm == pm.data,
            "scalar premul が AVX2 と一致しない ({w}x{h})"
        );
        enc
    }

    #[test]
    fn gamma_roundtrip() {
        let vals = [
            1u32,
            2,
            3,
            4,
            5,
            255,
            256,
            4096,
            65535,
            u32::MAX >> 1,
            u32::MAX,
        ];
        let mut bw = BitWriter {
            out: Vec::new(),
            acc: 0,
            n: 0,
        };
        for &v in &vals {
            bw.gamma(v);
        }
        let bytes = bw.finish();
        let mut br = BitReader {
            data: &bytes,
            pos: 0,
        };
        for &v in &vals {
            assert_eq!(br.gamma().unwrap(), v);
        }
    }

    #[test]
    fn ycocg_r8_is_exact_bijection() {
        for r in (0..=255u8).step_by(3) {
            for g in (0..=255u8).step_by(3) {
                for b in 0..=255u8 {
                    let p = color_forward(ColorXform::YCoCgR8, [r, g, b, 200]);
                    let (_, dr, dg, db) = color_reconstruct(
                        ColorXform::YCoCgR8,
                        p[0] as i32,
                        p[1] as i32,
                        p[2] as i32,
                        200,
                    );
                    assert_eq!((dr as u8, dg as u8, db as u8), (r, g, b));
                }
            }
        }
    }

    #[test]
    fn v1_backward_compatibility() {
        for alpha in [false, true] {
            for ctx_on in [false, true] {
                let img = test_image(129, 97, alpha, 17);
                let v1 = encode_v1_compat(129, 97, &img, 4, ctx_on);
                assert_eq!(v1[4], VERSION_V1);
                let (w, h, dec) = decode_rgba(&v1).unwrap();
                assert_eq!((w, h), (129, 97));
                assert!(
                    dec == img,
                    "v1 straight mismatch alpha={alpha} ctx={ctx_on}"
                );
                let pm = decode_pixmap(&v1).unwrap();
                assert!(pm == Pixmap::from_rgba_straight(129, 97, &img));
            }
        }
    }

    #[test]
    fn roundtrip_opaque_and_alpha_various_sizes() {
        for (w, h) in [
            (1u32, 1u32),
            (17, 13),
            (33, 31),
            (64, 5),
            (5, 64),
            (131, 137), // > LANES8_MIN_PIXELS、非 8 の倍数高さ
            (257, 199),
        ] {
            for alpha in [false, true] {
                let img = test_image(w, h, alpha, (w * 31 + h) as u64);
                for strips in [1, 4] {
                    check_roundtrip(w, h, &img, strips);
                }
            }
        }
    }

    #[test]
    fn roundtrip_full_hd_one_and_four_strips() {
        let (w, h) = (1920u32, 1080u32);
        for alpha in [false, true] {
            let img = test_image(w, h, alpha, 7);
            let one = check_roundtrip(w, h, &img, 1);
            let four = check_roundtrip(w, h, &img, 4);
            assert_eq!(one[15], 1);
            assert_eq!(four[15], 4);
            assert_ne!(four[5] & FLAG_LANES8, 0);
            // 並列経路と直列経路が同じ結果になること（1920x1080 は並列閾値以上）。
            let hd = parse(&four).unwrap();
            let mut serial = vec![0u8; img.len()];
            for (si, &(y0, y1)) in hd.strips.iter().enumerate() {
                let rows = &mut serial[y0 * w as usize * 4..y1 * w as usize * 4];
                decode_strip(&hd, si, rows, true, true).unwrap();
            }
            assert!(serial == decode_pixmap(&four).unwrap().data);
        }
    }

    #[test]
    fn tight_crop_and_dirty_transparent_pixels() {
        // 1) 全ゼロ画像。
        let zero = vec![0u8; 320 * 240 * 4];
        let enc_zero = check_roundtrip(320, 240, &zero, 4);
        assert_eq!(enc_zero.len(), HEADER_LEN + 16);
        assert_ne!(enc_zero[5] & FLAG_CROP, 0);

        // 2) 外周が全ゼロ、中央だけ描画された立ち絵風画像（クロップ発動 + 8 レーン）。
        let (w, h) = (300u32, 400u32);
        let mut sprite = vec![0u8; (w * h * 4) as usize];
        let center = test_image(140, 220, true, 99);
        for y in 0..220usize {
            let dst = ((y + 90) * w as usize + 80) * 4;
            let src = y * 140 * 4;
            sprite[dst..dst + 140 * 4].copy_from_slice(&center[src..src + 140 * 4]);
        }
        let enc_sprite = check_roundtrip(w, h, &sprite, 4);
        assert_ne!(enc_sprite[5] & FLAG_CROP, 0);

        // 3) 枠外に a=0 かつ RGB 非ゼロの画素がある場合はクロップされず完全一致すること。
        let mut dirty = sprite.clone();
        dirty[0..4].copy_from_slice(&[12, 34, 56, 0]);
        dirty[(w * h * 4 - 4) as usize..].copy_from_slice(&[99, 0, 1, 0]);
        let enc_dirty = check_roundtrip(w, h, &dirty, 4);
        assert_eq!(enc_dirty[5] & FLAG_CROP, 0);
    }

    #[test]
    fn edge_cases_roundtrip() {
        let mut s = 9u64;
        let noise: Vec<u8> = (0..40 * 30 * 4).map(|_| lcg(&mut s) as u8).collect();
        let transparent: Vec<u8> = (0..20 * 20).flat_map(|i| [i as u8, 7, 200, 0]).collect();
        let solid = [12u8, 34, 56, 255].repeat(50 * 40);
        check_roundtrip(40, 30, &noise, 4);
        check_roundtrip(20, 20, &transparent, 2);
        check_roundtrip(50, 40, &solid, 3);
        let tall = test_image(1, 300, true, 3);
        check_roundtrip(1, 300, &tall, MAX_STRIPS + 10);
    }

    #[test]
    fn encoder_is_deterministic_and_rejects_bad_input() {
        let img = test_image(40, 40, true, 1);
        assert_eq!(
            encode(40, 40, &img, 4).unwrap(),
            encode(40, 40, &img, 4).unwrap()
        );
        assert!(encode(40, 39, &img, 4).is_err());
        assert!(encode(0, 0, &[], 1).is_err());
        assert!(encode(20_000, 1, &[], 1).is_err());
    }

    fn sample() -> Vec<u8> {
        encode(37, 29, &test_image(37, 29, true, 5), 3).unwrap()
    }

    fn sample_lanes8() -> Vec<u8> {
        encode(160, 133, &test_image(160, 133, true, 11), 4).unwrap()
    }

    #[test]
    fn every_truncation_is_an_error() {
        let enc = sample();
        for len in 0..enc.len() {
            assert!(decode_rgba(&enc[..len]).is_err(), "len={len}");
            assert!(decode_pixmap(&enc[..len]).is_err(), "len={len}");
        }
        let mut longer = enc.clone();
        longer.push(0);
        assert!(decode_rgba(&longer).is_err());
    }

    #[test]
    fn malformed_headers_are_errors() {
        let enc = sample();
        let patch = |i: usize, v: &[u8]| {
            let mut e = enc.clone();
            e[i..i + v.len()].copy_from_slice(v);
            e
        };
        assert!(decode_rgba(&patch(0, b"NIMX")).is_err());
        assert!(decode_rgba(&patch(4, &[3])).is_err());
        assert!(decode_rgba(&patch(4, &[0])).is_err());
        assert!(decode_rgba(&patch(5, &[0x80 | FLAG_ALPHA])).is_err());
        assert!(decode_rgba(&patch(5, &[3 << CTX_SHIFT])).is_err());
        assert!(decode_rgba(&patch(5, &[3 << COLOR_SHIFT])).is_err());
        assert!(decode_rgba(&patch(6, &0u32.to_le_bytes())).is_err());
        assert!(decode_rgba(&patch(6, &100_000u32.to_le_bytes())).is_err());
        assert!(decode_rgba(&patch(6, &16384u32.to_le_bytes())).is_err());
        assert!(decode_rgba(&patch(10, &16384u32.to_le_bytes())).is_err());
        assert!(decode_rgba(&patch(14, &[MAX_TILE_SHIFT + 1])).is_err());
        assert!(decode_rgba(&patch(15, &[0])).is_err());
        assert!(decode_rgba(&patch(15, &[(MAX_STRIPS + 1) as u8])).is_err());
        assert!(decode_rgba(&patch(16, &u32::MAX.to_le_bytes())).is_err());
        assert!(decode_rgba(&patch(20, &u32::MAX.to_le_bytes())).is_err());
        assert!(decode_rgba(&patch(20, &1u32.to_le_bytes())).is_err());
        // v1 では予測モード 5 以上を拒否。
        let v1 = encode_v1_compat(37, 29, &test_image(37, 29, true, 5), 3, true);
        let mut bad_v1 = v1.clone();
        let modes_at = HEADER_LEN + 4 * v1[15] as usize;
        bad_v1[modes_at] = 0x55;
        assert!(decode_rgba(&bad_v1).is_err());
        // 高さ 2 の画像を 3 ストリップには分けられない。
        let small = encode(3, 2, &test_image(3, 2, false, 1), 1).unwrap();
        let mut bad = small.clone();
        bad[15] = 3;
        assert!(decode_rgba(&bad).is_err());
        // FLAG_LANES8 で高さ不足のストリップは拒否。
        let mut bad_l8 = small.clone();
        bad_l8[5] |= FLAG_LANES8;
        assert!(decode_rgba(&bad_l8).is_err());
        // 不正なクロップ座標（はみ出し・空クロップの余剰データ）。
        let mut bad_crop = vec![0u8; HEADER_LEN + 16];
        bad_crop[0..4].copy_from_slice(MAGIC);
        bad_crop[4] = VERSION_V2;
        bad_crop[5] = FLAG_ALPHA | FLAG_CROP;
        bad_crop[6..10].copy_from_slice(&10u32.to_le_bytes());
        bad_crop[10..14].copy_from_slice(&10u32.to_le_bytes());
        bad_crop[15] = 1;
        bad_crop[20..24].copy_from_slice(&8u32.to_le_bytes()); // crop_x = 8
        bad_crop[28..32].copy_from_slice(&5u32.to_le_bytes()); // crop_w = 5 -> 8+5 > 10
        bad_crop[32..36].copy_from_slice(&5u32.to_le_bytes());
        assert!(decode_rgba(&bad_crop).is_err());
    }

    #[test]
    fn frequency_table_sums_are_validated() {
        let mut bw = BitWriter {
            out: Vec::new(),
            acc: 0,
            n: 0,
        };
        for _ in 0..NCTX_COMPACT {
            bw.gamma(2);
            bw.gamma(1);
            bw.gamma(PROB_SCALE - 1);
        }
        assert!(parse_tables(&bw.finish(), NCTX_COMPACT).is_err());
        let mut bw = BitWriter {
            out: Vec::new(),
            acc: 0,
            n: 0,
        };
        bw.gamma(3);
        bw.gamma(1);
        bw.gamma(PROB_SCALE);
        bw.gamma(1);
        bw.gamma(1);
        assert!(parse_tables(&bw.finish(), NCTX_COMPACT).is_err());
        let mut bw = BitWriter {
            out: Vec::new(),
            acc: 0,
            n: 0,
        };
        bw.gamma(2);
        bw.gamma(300);
        bw.gamma(PROB_SCALE);
        assert!(parse_tables(&bw.finish(), NCTX_COMPACT).is_err());
    }

    #[test]
    fn symbol_delta_overflow_is_an_error() {
        let tables = |nctx: usize, prefix: u32, delta: u32| {
            let mut bw = BitWriter {
                out: Vec::new(),
                acc: 0,
                n: 0,
            };
            bw.gamma(prefix + 2);
            for _ in 0..prefix {
                bw.gamma(1);
                bw.gamma(1);
            }
            bw.gamma(delta);
            bw.gamma(PROB_SCALE - prefix);
            for _ in 1..nctx {
                bw.gamma(1);
            }
            bw.finish()
        };
        for enc in [
            encode_v1_compat(37, 29, &test_image(37, 29, true, 5), 3, true),
            sample(),
        ] {
            let hd = parse(&enc).unwrap();
            let nctx = hd.tables.nctx();
            let tile = 1usize << enc[14];
            let ntiles = hd.crop_w.div_ceil(tile) * hd.crop_h.div_ceil(tile);
            let crop_extra = if hd.version == VERSION_V2 && (enc[5] & FLAG_CROP != 0) {
                16
            } else {
                0
            };
            let at = HEADER_LEN + crop_extra + 4 * enc[15] as usize + ntiles.div_ceil(2);
            let old_len = u32::from_le_bytes(enc[16..20].try_into().unwrap()) as usize;
            for prefix in 0..=2 {
                assert!(
                    parse_tables(&tables(nctx, prefix, 1), nctx).is_ok(),
                    "prefix={prefix}"
                );
                let bad = tables(nctx, prefix, u32::MAX);
                let mut e = enc[..at].to_vec();
                e.extend_from_slice(&bad);
                e.extend_from_slice(&enc[at + old_len..]);
                e[16..20].copy_from_slice(&(bad.len() as u32).to_le_bytes());
                for err in [decode_rgba(&e).err(), decode_pixmap(&e).err()] {
                    let err = err.unwrap_or_else(|| panic!("prefix={prefix}: Err になりません"));
                    assert!(err.to_string().contains("範囲外"), "prefix={prefix}: {err}");
                }
            }
        }
    }

    #[test]
    fn fuzz_corruption_never_panics() {
        let encs = [
            sample(),
            sample_lanes8(),
            encode(64, 64, &test_image(64, 64, false, 2), 4).unwrap(),
            encode_v1_compat(64, 64, &test_image(64, 64, true, 3), 4, true),
        ];
        let mut s = 42u64;
        for enc in &encs {
            for _ in 0..2000 {
                let mut e = enc.clone();
                for _ in 0..1 + lcg(&mut s) % 4 {
                    let i = lcg(&mut s) as usize % e.len();
                    e[i] ^= 1 << (lcg(&mut s) % 8);
                }
                if let Ok((w, h, px)) = decode_rgba(&e) {
                    assert_eq!(px.len(), w as usize * h as usize * 4);
                }
                let _ = decode_pixmap(&e);
            }
        }
    }

    #[test]
    fn stream_payload_corruption_is_detected() {
        for enc in [sample(), sample_lanes8()] {
            let tail = enc.len() - 8;
            let mut detected = 0;
            for i in tail..enc.len() {
                let mut e = enc.clone();
                e[i] ^= 0x10;
                detected += decode_rgba(&e).is_err() as u32;
            }
            assert!(
                detected >= 7,
                "末尾ストリームの破損 8 件中 {detected} 件しか検出できない"
            );
        }
    }
}

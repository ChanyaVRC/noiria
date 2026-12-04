//! NIMG: noiria 独自のロスレス RGBA 画像形式（pak 内の画像用）。
//!
//! 変換: subtract-green（R−G, B−G）→ 32px タイルごとに 5 種の空間予測
//! （Sub/Up/Avg/Paeth/MED）から最小コストを選択 → 残差を zigzag で 1 バイト記号化
//! → 文脈分割した静的 rANS（12bit 確率・32bit 状態・16bit 出力語、チャネルごとに
//! 4 状態をインターリーブ）。文脈分割の有無はエンコーダが小さい方を選ぶ。
//! 画像は水平ストリップに分割して独立に符号化するので、デコードはストリップ並列にできる。
//!
//! ```text
//! offset size
//! 0      4    "NIMG"
//! 4      1    version (= 1)
//! 5      1    flags: bit0 = アルファあり, bit1 = 文脈分割あり（他のビットは 0）
//! 6      4    width  (u32 LE)
//! 10     4    height (u32 LE)
//! 14     1    tile_shift（タイル一辺 = 1 << tile_shift）
//! 15     1    strip_count
//! 16     4    tables_len (u32 LE)
//! 20     4*n  ストリップごとの rANS ストリームのバイト長 (u32 LE)
//! ..     ⌈tiles/2⌉  タイルごとの予測モード（下位ニブルが先）
//! ..     tables_len  文脈ごとの疎な頻度表（Elias gamma のビット列）
//! ..     ストリップの rANS ストリーム（16bit LE 語）を順に連結
//! ```
//!
//! デコーダは外部入力をすべて検査し、不正な入力は panic せず Err を返す
//! （ストリームの語数とデコード後の rANS 状態まで照合するので、途中の破損も検出する）。

use anyhow::{Context, Result, bail, ensure};

use crate::pixmap::{Pixmap, checked_dims};

pub const MAGIC: &[u8; 4] = b"NIMG";
const VERSION: u8 = 1;
const HEADER_LEN: usize = 20;
const FLAG_ALPHA: u8 = 1;
const FLAG_CTX: u8 = 2;
/// エンコーダのタイル一辺 (32px)。
const TILE_SHIFT: u32 = 5;
const MAX_TILE_SHIFT: u8 = 14;
pub const MAX_STRIPS: usize = 64;
/// これ以上の画素数ならストリップ並列でデコードする（小さい画像はスレッド起動の方が高くつく）。
const PARALLEL_MIN_PIXELS: usize = 262_144;

const PROB_BITS: u32 = 12;
const PROB_SCALE: u32 = 1 << PROB_BITS;
const RANS_L: u32 = 1 << 16;

const MODES: u8 = 5;
const NCTX: usize = 19;
const CTX_G: usize = 0; // 6 文脈: 周辺の G の変化量
const CTX_R: usize = 6; // 5 文脈: G 残差の大きさ
const CTX_B: usize = 11; // 5 文脈: G/R 残差の大きさ
const CTX_A: usize = 16; // 3 文脈: 周辺が全不透明/全透明/その他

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

/// subtract-green 後の 1 画素 [G, R−G, B−G, A]。
type Px = [i16; 4];

#[inline(always)]
fn predict(mode: u8, a: i16, b: i16, c: i16) -> i16 {
    match mode {
        0 => a,
        1 => b,
        2 => ((a as i32 + b as i32) >> 1) as i16,
        3 => {
            let p = a as i32 + b as i32 - c as i32;
            let pa = (p - a as i32).abs();
            let pb = (p - b as i32).abs();
            let pc = (p - c as i32).abs();
            if pa <= pb && pa <= pc {
                a
            } else if pb <= pc {
                b
            } else {
                c
            }
        }
        _ => {
            let (lo, hi) = if a < b { (a, b) } else { (b, a) };
            if c >= hi {
                lo
            } else if c <= lo {
                hi
            } else {
                a + b - c
            }
        }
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
fn g_ctx(a: i16, b: i16, c: i16, tr: i16) -> usize {
    let act = (a - c).unsigned_abs() as u32
        + (b - c).unsigned_abs() as u32
        + (b - tr).unsigned_abs() as u32;
    CTX_G + QG[act.min(255) as usize] as usize
}

#[inline(always)]
fn a_ctx(a: i16, b: i16, c: i16) -> usize {
    CTX_A
        + match (a == b && b == c, a) {
            (true, 255) => 0,
            (true, 0) => 1,
            _ => 2,
        }
}

/// 高さ `h` を `n` 本（`1 <= n <= h`。どのストリップも 1 行以上）に均等分割した行範囲。
fn strip_bounds(h: usize, n: usize) -> Vec<(usize, usize)> {
    (0..n).map(|i| (i * h / n, (i + 1) * h / n)).collect()
}

/// 行ごとの近傍バッファ。添字 `x + 1` が画素 `x`、0 と `w + 1` は端の複製。
struct Rows {
    prev: Vec<Px>,
    cur: Vec<Px>,
}

impl Rows {
    fn new(w: usize) -> Self {
        Self {
            prev: vec![[0; 4]; w + 2],
            cur: vec![[0; 4]; w + 2],
        }
    }

    fn start_strip(&mut self) {
        self.prev.fill([0; 4]);
    }

    fn start_row(&mut self) {
        let w = self.prev.len() - 2;
        self.prev[0] = self.prev[1];
        self.prev[w + 1] = self.prev[w];
        self.cur[0] = self.prev[1];
    }

    fn end_row(&mut self) {
        std::mem::swap(&mut self.prev, &mut self.cur);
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

/// 1 ストリップぶんの記号列（デコード順）。`ctx` は文脈分割ありのときの文脈番号。
struct StripSymbols {
    syms: Vec<u8>,
    ctx: Vec<u8>,
}

/// 頻度表のビット列と、ストリップごとの rANS 語列。
fn entropy_code(strips: &[StripSymbols], nch: usize, ctx_on: bool) -> (Vec<u8>, Vec<Vec<u16>>) {
    let fixed_ctx = [CTX_G, CTX_R, CTX_B, CTX_A];
    let ctx_of = |s: &StripSymbols, i: usize| {
        if ctx_on {
            s.ctx[i] as usize
        } else {
            fixed_ctx[i % nch]
        }
    };
    let mut hist = vec![[0u32; 256]; NCTX];
    for s in strips {
        for (i, &sym) in s.syms.iter().enumerate() {
            hist[ctx_of(s, i)][sym as usize] += 1;
        }
    }
    let freqs: Vec<[u32; 256]> = hist.iter().map(normalize).collect();
    let starts: Vec<[u32; 256]> = freqs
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
        .collect();

    let mut bw = BitWriter {
        out: Vec::new(),
        acc: 0,
        n: 0,
    };
    for f in &freqs {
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
    let tables = bw.finish();

    let streams = strips
        .iter()
        .map(|s| {
            let mut st = [RANS_L; 4];
            let mut out: Vec<u16> = Vec::with_capacity(s.syms.len() / 2);
            for (i, &sym) in s.syms.iter().enumerate().rev() {
                let c = ctx_of(s, i);
                let freq = freqs[c][sym as usize];
                let start = starts[c][sym as usize];
                let x = &mut st[i % nch];
                let x_max = ((RANS_L >> PROB_BITS) << 16) as u64 * freq as u64;
                if *x as u64 >= x_max {
                    out.push(*x as u16);
                    *x >>= 16;
                }
                *x = ((*x / freq) << PROB_BITS) + (*x % freq) + start;
            }
            for x in st[..nch].iter().rev() {
                out.push(*x as u16);
                out.push((*x >> 16) as u16);
            }
            out.reverse();
            out
        })
        .collect();
    (tables, streams)
}

/// straight RGBA8 を NIMG へ符号化する。`strips` はストリップ数の上限
/// （1..=`MAX_STRIPS` に丸め、行数より多くはしない）。出力は入力に対して決定的。
pub fn encode(width: u32, height: u32, rgba: &[u8], strips: usize) -> Result<Vec<u8>> {
    let bytes = checked_dims(width, height).map_err(anyhow::Error::msg)?;
    ensure!(width > 0 && height > 0, "NIMG: 空の画像は符号化できません");
    ensure!(rgba.len() == bytes, "NIMG: RGBA の長さが寸法と一致しません");
    let (w, h) = (width as usize, height as usize);
    let (pixels, _) = rgba.as_chunks::<4>();
    let alpha = pixels.iter().any(|p| p[3] != 255);
    let nch = if alpha { 4 } else { 3 };
    let plane: Vec<Px> = pixels
        .iter()
        .map(|p| {
            let g = p[1] as i16;
            [g, p[0] as i16 - g, p[2] as i16 - g, p[3] as i16]
        })
        .collect();
    let bounds = strip_bounds(h, strips.clamp(1, MAX_STRIPS).min(h));
    let ntx = w.div_ceil(1 << TILE_SHIFT);
    let nty = h.div_ceil(1 << TILE_SHIFT);
    let mut rows = Rows::new(w);

    // タイルごとの予測モード: 全チャネルの zigzag 残差のビット長の総和が最小のもの。
    let mut cost = vec![[0u64; MODES as usize]; ntx * nty];
    for &(y0, y1) in &bounds {
        rows.start_strip();
        for y in y0..y1 {
            rows.start_row();
            let ty = y >> TILE_SHIFT;
            for x in 0..w {
                let (a, b, c) = (rows.cur[x], rows.prev[x + 1], rows.prev[x]);
                let v = plane[y * w + x];
                let tile = &mut cost[ty * ntx + (x >> TILE_SHIFT)];
                for (m, tc) in tile.iter_mut().enumerate() {
                    for ch in 0..nch {
                        let e = v[ch] as i32 - predict(m as u8, a[ch], b[ch], c[ch]) as i32;
                        *tc += (32 - (zigzag(e) as u32 + 1).leading_zeros()) as u64;
                    }
                }
                rows.cur[x + 1] = v;
            }
            rows.end_row();
        }
    }
    let modes: Vec<u8> = cost
        .iter()
        .map(|c| (0..MODES).min_by_key(|&m| c[m as usize]).unwrap())
        .collect();

    let mut strip_syms = Vec::with_capacity(bounds.len());
    for &(y0, y1) in &bounds {
        let n = (y1 - y0) * w * nch;
        let mut s = StripSymbols {
            syms: Vec::with_capacity(n),
            ctx: Vec::with_capacity(n),
        };
        rows.start_strip();
        for y in y0..y1 {
            rows.start_row();
            let ty = y >> TILE_SHIFT;
            for x in 0..w {
                let (a, b, c, tr) = (
                    rows.cur[x],
                    rows.prev[x + 1],
                    rows.prev[x],
                    rows.prev[x + 2],
                );
                let m = modes[ty * ntx + (x >> TILE_SHIFT)];
                let v = plane[y * w + x];
                let res = |ch: usize| zigzag(v[ch] as i32 - predict(m, a[ch], b[ch], c[ch]) as i32);
                let (sg, sr, sb) = (res(0), res(1), res(2));
                s.syms.extend_from_slice(&[sg, sr, sb]);
                s.ctx.extend_from_slice(&[
                    g_ctx(a[0], b[0], c[0], tr[0]) as u8,
                    (CTX_R + QR[sg as usize] as usize) as u8,
                    (CTX_B + QR[sg.max(sr) as usize] as usize) as u8,
                ]);
                if alpha {
                    s.syms.push(res(3));
                    s.ctx.push(a_ctx(a[3], b[3], c[3]) as u8);
                }
                rows.cur[x + 1] = v;
            }
            rows.end_row();
        }
        strip_syms.push(s);
    }

    let coded_len =
        |(t, s): &(Vec<u8>, Vec<Vec<u16>>)| t.len() + s.iter().map(|w| w.len() * 2).sum::<usize>();
    let with_ctx = entropy_code(&strip_syms, nch, true);
    let without_ctx = entropy_code(&strip_syms, nch, false);
    let ctx_on = coded_len(&with_ctx) <= coded_len(&without_ctx);
    let (tables, streams) = if ctx_on { with_ctx } else { without_ctx };

    let mut out = Vec::new();
    out.extend_from_slice(MAGIC);
    out.push(VERSION);
    out.push(if alpha { FLAG_ALPHA } else { 0 } | if ctx_on { FLAG_CTX } else { 0 });
    out.extend_from_slice(&width.to_le_bytes());
    out.extend_from_slice(&height.to_le_bytes());
    out.push(TILE_SHIFT as u8);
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
    Ok(out)
}

// ------------------------------------------------------------------ デコーダ

/// 文脈ごとの復号表。`sym[slot]` がスロットの記号、`sf[s]` が `(freq << 16) | start`。
#[derive(Clone)]
struct Table {
    sym: [u8; PROB_SCALE as usize],
    sf: [u32; 256],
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

fn parse_tables(data: &[u8]) -> Result<Vec<Table>> {
    let mut br = BitReader { data, pos: 0 };
    let mut tables = vec![
        Table {
            sym: [0; PROB_SCALE as usize],
            sf: [0; 256],
        };
        NCTX
    ];
    for t in &mut tables {
        let nnz = br.gamma()? - 1;
        ensure!(nnz <= 256, "NIMG: 頻度表の記号数が不正です");
        let mut next_sym = 0u32;
        let mut start = 0u32;
        for _ in 0..nnz {
            let s = next_sym.saturating_add(br.gamma()? - 1);
            ensure!(s < 256, "NIMG: 頻度表の記号が範囲外です");
            let f = br.gamma()?;
            ensure!(f <= PROB_SCALE - start, "NIMG: 頻度の合計が範囲外です");
            t.sf[s as usize] = (f << 16) | start;
            t.sym[start as usize..(start + f) as usize].fill(s as u8);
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
    Ok(tables)
}

struct Header<'a> {
    width: u32,
    height: u32,
    alpha: bool,
    ctx: bool,
    tile_shift: u32,
    modes: Vec<u8>,
    tables: Vec<Table>,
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
    ensure!(data[4] == VERSION, "NIMG: 非対応のバージョン {}", data[4]);
    let flags = data[5];
    ensure!(
        flags & !(FLAG_ALPHA | FLAG_CTX) == 0,
        "NIMG: 未知のフラグ {flags:#x}"
    );
    let u32_at = |o: usize| u32::from_le_bytes(data[o..o + 4].try_into().unwrap());
    let (width, height) = (u32_at(6), u32_at(10));
    checked_dims(width, height).map_err(anyhow::Error::msg)?;
    ensure!(width > 0 && height > 0, "NIMG: 画像サイズが 0 です");
    let tile_shift = data[14];
    ensure!(tile_shift <= MAX_TILE_SHIFT, "NIMG: タイルサイズが不正です");
    let nstrips = data[15] as usize;
    ensure!(
        (1..=MAX_STRIPS).contains(&nstrips) && nstrips <= height as usize,
        "NIMG: ストリップ数 {nstrips} は非対応"
    );
    let strips = strip_bounds(height as usize, nstrips);
    let tables_len = u32_at(16) as usize;
    let alpha = flags & FLAG_ALPHA != 0;
    let nch = if alpha { 4 } else { 3 };

    let mut pos = HEADER_LEN;
    let lens: Vec<usize> = take(data, &mut pos, 4 * nstrips)?
        .as_chunks::<4>()
        .0
        .iter()
        .map(|b| u32::from_le_bytes(*b) as usize)
        .collect();

    let tile = 1usize << tile_shift;
    let ntiles = (width as usize).div_ceil(tile) * (height as usize).div_ceil(tile);
    let mode_bytes = take(data, &mut pos, ntiles.div_ceil(2))?;
    let mut modes = Vec::with_capacity(ntiles);
    for i in 0..ntiles {
        let m = (mode_bytes[i / 2] >> ((i & 1) * 4)) & 0x0F;
        ensure!(m < MODES, "NIMG: 予測モード {m} は非対応");
        modes.push(m);
    }
    if ntiles % 2 == 1 {
        ensure!(
            mode_bytes[ntiles / 2] >> 4 == 0,
            "NIMG: 予測モードの詰め物が不正です"
        );
    }
    let tables = parse_tables(take(data, &mut pos, tables_len)?)?;

    let mut streams = Vec::with_capacity(nstrips);
    for len in lens {
        ensure!(
            len % 2 == 0 && len >= 4 * nch,
            "NIMG: ストリームの長さが不正です"
        );
        streams.push(take(data, &mut pos, len)?.as_chunks::<2>().0);
    }
    ensure!(pos == data.len(), "NIMG: 末尾に余分なデータがあります");

    Ok(Header {
        width,
        height,
        alpha,
        ctx: flags & FLAG_CTX != 0,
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
fn decode_symbol(x: &mut u32, t: &Table, words: &mut Words) -> u8 {
    let slot = *x & (PROB_SCALE - 1);
    let s = t.sym[slot as usize];
    let sf = t.sf[s as usize];
    // 検証済みの表では slot ∈ [start, start + freq) なので、結果は freq·2^20 未満に収まる。
    *x = (sf >> 16) * (*x >> PROB_BITS) + slot - (sf & 0xFFFF);
    if *x < RANS_L {
        *x = (*x << 16) | words.next();
    }
    s
}

struct RunCtx<'a, 'b> {
    prev: &'a [Px],
    cur: &'a mut [Px],
    out: &'a mut [u8],
    states: &'a mut [u32; 4],
    tables: &'a [Table],
    words: &'a mut Words<'b>,
}

/// 1 行の `x0..x1` を予測モード `M` で復号する。`C` = 文脈分割、`A` = アルファあり、
/// `P` = プリマルチプライして出力。組み合わせごとに単相化して内側ループの分岐を消す。
#[inline(never)]
fn run<const M: u8, const C: bool, const A: bool, const P: bool>(
    x0: usize,
    x1: usize,
    r: &mut RunCtx,
) {
    let mut s = *r.states;
    let t = r.tables;
    for x in x0..x1 {
        let (a, b, c, tr) = (r.cur[x], r.prev[x + 1], r.prev[x], r.prev[x + 2]);
        let cg = if C {
            g_ctx(a[0], b[0], c[0], tr[0])
        } else {
            CTX_G
        };
        let sg = decode_symbol(&mut s[0], &t[cg], r.words);
        let g = (predict(M, a[0], b[0], c[0]) as i32 + unzigzag(sg)) & 255;
        let cr = if C {
            CTX_R + QR[sg as usize] as usize
        } else {
            CTX_R
        };
        let sr = decode_symbol(&mut s[1], &t[cr], r.words);
        let red = (g + ((predict(M, a[1], b[1], c[1]) as i32 + unzigzag(sr)) & 255)) & 255;
        let cb = if C {
            CTX_B + QR[sg.max(sr) as usize] as usize
        } else {
            CTX_B
        };
        let sb = decode_symbol(&mut s[2], &t[cb], r.words);
        let blue = (g + ((predict(M, a[2], b[2], c[2]) as i32 + unzigzag(sb)) & 255)) & 255;
        let al = if A {
            let ca = if C { a_ctx(a[3], b[3], c[3]) } else { CTX_A };
            let sa = decode_symbol(&mut s[3], &t[ca], r.words);
            (predict(M, a[3], b[3], c[3]) as i32 + unzigzag(sa)) & 255
        } else {
            255
        };
        r.cur[x + 1] = [g as i16, (red - g) as i16, (blue - g) as i16, al as i16];
        let o: &mut [u8; 4] = (&mut r.out[x * 4..x * 4 + 4]).try_into().unwrap();
        *o = if A && P {
            // Pixmap のプリマルチプライ（round(v·a/255)）と同じ式。
            let m = |v: i32| ((v * al + 127) / 255) as u8;
            [m(red), m(g), m(blue), al as u8]
        } else {
            [red as u8, g as u8, blue as u8, al as u8]
        };
    }
    *r.states = s;
}

type RunFn = fn(usize, usize, &mut RunCtx);

fn pick_run(mode: u8, ctx: bool, alpha: bool, premul: bool) -> RunFn {
    macro_rules! by_mode {
        ($c:literal, $a:literal, $p:literal) => {
            match mode {
                0 => run::<0, $c, $a, $p>,
                1 => run::<1, $c, $a, $p>,
                2 => run::<2, $c, $a, $p>,
                3 => run::<3, $c, $a, $p>,
                _ => run::<4, $c, $a, $p>,
            }
        };
    }
    match (ctx, alpha, premul) {
        (false, false, false) => by_mode!(false, false, false),
        (false, false, true) => by_mode!(false, false, true),
        (false, true, false) => by_mode!(false, true, false),
        (false, true, true) => by_mode!(false, true, true),
        (true, false, false) => by_mode!(true, false, false),
        (true, false, true) => by_mode!(true, false, true),
        (true, true, false) => by_mode!(true, true, false),
        (true, true, true) => by_mode!(true, true, true),
    }
}

/// ストリップ `si` を `out`（そのストリップの行だけ）へ復号する。
fn decode_strip(hd: &Header, si: usize, out: &mut [u8], premul: bool) -> Result<()> {
    let w = hd.width as usize;
    let (y0, y1) = hd.strips[si];
    let nch = if hd.alpha { 4 } else { 3 };
    let mut words = Words {
        words: hd.streams[si],
        pos: 0,
    };
    let mut states = [0u32; 4];
    for x in &mut states[..nch] {
        *x = (words.next() << 16) | words.next();
    }
    let mut rows = Rows::new(w);
    let fns: [RunFn; MODES as usize] =
        std::array::from_fn(|m| pick_run(m as u8, hd.ctx, hd.alpha, premul));
    let tile = 1usize << hd.tile_shift;
    let ntx = w.div_ceil(tile);
    for (y, row_out) in (y0..y1).zip(out.chunks_exact_mut(w * 4)) {
        rows.start_row();
        let mut r = RunCtx {
            prev: &rows.prev,
            cur: &mut rows.cur,
            out: row_out,
            states: &mut states,
            tables: &hd.tables,
            words: &mut words,
        };
        let ty = y >> hd.tile_shift;
        for tx in 0..ntx {
            let x0 = tx * tile;
            fns[hd.modes[ty * ntx + tx] as usize](x0, (x0 + tile).min(w), &mut r);
        }
        rows.end_row();
    }
    ensure!(
        words.pos == words.words.len(),
        "NIMG: ストリーム {si} の長さが復号結果と一致しません"
    );
    ensure!(
        states[..nch].iter().all(|&x| x == RANS_L),
        "NIMG: ストリーム {si} が破損しています"
    );
    Ok(())
}

fn decode_into(hd: &Header, out: &mut [u8], premul: bool) -> Result<()> {
    let row_bytes = hd.width as usize * 4;
    let mut chunks = Vec::with_capacity(hd.strips.len());
    let mut rest = out;
    for &(y0, y1) in &hd.strips {
        let (chunk, r) = rest.split_at_mut((y1 - y0) * row_bytes);
        chunks.push(chunk);
        rest = r;
    }
    let pixels = hd.width as usize * hd.height as usize;
    if chunks.len() == 1 || pixels < PARALLEL_MIN_PIXELS {
        for (si, chunk) in chunks.into_iter().enumerate() {
            decode_strip(hd, si, chunk, premul)?;
        }
        return Ok(());
    }
    std::thread::scope(|s| {
        let mut it = chunks.into_iter().enumerate();
        let (first_si, first) = it.next().unwrap();
        let handles: Vec<_> = it
            .map(|(si, chunk)| s.spawn(move || decode_strip(hd, si, chunk, premul)))
            .collect();
        decode_strip(hd, first_si, first, premul)?;
        for h in handles {
            h.join()
                .unwrap_or_else(|_| bail!("NIMG: デコードスレッドが異常終了しました"))?;
        }
        Ok(())
    })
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
    decode_into(&hd, &mut rgba, false)?;
    Ok((hd.width, hd.height, rgba))
}

/// プリマルチプライ済みの `Pixmap` へ直接復号する（straight 経由の再走査なし）。
/// 結果は `Pixmap::from_rgba_straight(decode_rgba(..))` と一致する。
pub fn decode_pixmap(data: &[u8]) -> Result<Pixmap> {
    let hd = parse(data)?;
    let mut pm = Pixmap::try_new(hd.width, hd.height).map_err(anyhow::Error::msg)?;
    decode_into(&hd, &mut pm.data, true)?;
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
    fn roundtrip_opaque_and_alpha_various_sizes() {
        for (w, h) in [(1u32, 1u32), (17, 13), (33, 31), (64, 5), (5, 64)] {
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
            // 並列経路と直列経路が同じ結果になること（1920x1080 は並列閾値以上）。
            let hd = parse(&four).unwrap();
            let mut serial = vec![0u8; img.len()];
            for (si, &(y0, y1)) in hd.strips.iter().enumerate() {
                let rows = &mut serial[y0 * w as usize * 4..y1 * w as usize * 4];
                decode_strip(&hd, si, rows, true).unwrap();
            }
            assert!(serial == decode_pixmap(&four).unwrap().data);
        }
    }

    #[test]
    fn edge_cases_roundtrip() {
        // 全 256 値のノイズ、全透明（RGB も保持される）、単色、ストリップ上限を超える縦長画像。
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
        assert!(decode_rgba(&patch(4, &[2])).is_err());
        assert!(decode_rgba(&patch(5, &[0x80 | FLAG_ALPHA])).is_err());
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
        // 予測モードのニブルに 5 以上。
        let modes_at = HEADER_LEN + 4 * enc[15] as usize;
        assert!(decode_rgba(&patch(modes_at, &[0x55])).is_err());
        // 高さ 2 の画像を 3 ストリップには分けられない。
        let small = encode(3, 2, &test_image(3, 2, false, 1), 1).unwrap();
        let mut bad = small.clone();
        bad[15] = 3;
        assert!(decode_rgba(&bad).is_err());
    }

    #[test]
    fn frequency_table_sums_are_validated() {
        // 記号 0 に頻度 4095 だけ（合計 4096 未満）の表を 19 個。
        let mut bw = BitWriter {
            out: Vec::new(),
            acc: 0,
            n: 0,
        };
        for _ in 0..NCTX {
            bw.gamma(2);
            bw.gamma(1);
            bw.gamma(PROB_SCALE - 1);
        }
        assert!(parse_tables(&bw.finish()).is_err());
        // 合計超過。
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
        assert!(parse_tables(&bw.finish()).is_err());
        // 記号番号が 256 以上。
        let mut bw = BitWriter {
            out: Vec::new(),
            acc: 0,
            n: 0,
        };
        bw.gamma(2);
        bw.gamma(300);
        bw.gamma(PROB_SCALE);
        assert!(parse_tables(&bw.finish()).is_err());
    }

    #[test]
    fn symbol_delta_overflow_is_an_error() {
        // 文脈 0 に頻度 1 の記号を `prefix` 個置き、続く記号の差分を `delta` にした表（他の文脈は空）。
        let tables = |prefix: u32, delta: u32| {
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
            for _ in 1..NCTX {
                bw.gamma(1);
            }
            bw.finish()
        };
        let enc = sample();
        let tile = 1usize << enc[14];
        let ntiles = 37usize.div_ceil(tile) * 29usize.div_ceil(tile);
        let at = HEADER_LEN + 4 * enc[15] as usize + ntiles.div_ceil(2);
        let old_len = u32::from_le_bytes(enc[16..20].try_into().unwrap()) as usize;
        for prefix in 0..=2 {
            assert!(parse_tables(&tables(prefix, 1)).is_ok(), "prefix={prefix}");
            // next_sym + u32::MAX - 1 は u32 を溢れる（release では 0 に巻き戻って記号 0 を上書きしていた）。
            let bad = tables(prefix, u32::MAX);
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

    #[test]
    fn fuzz_corruption_never_panics() {
        let encs = [
            sample(),
            encode(64, 64, &test_image(64, 64, false, 2), 4).unwrap(),
        ];
        let mut s = 42u64;
        for enc in &encs {
            for _ in 0..3000 {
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
        let enc = sample();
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

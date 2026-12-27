//! JPEG デコーダ（自作）。ベースライン DCT (SOF0)・ハフマン符号のみ対応。
//! プログレッシブ (SOF2) や算術符号は非対応。出力は straight RGBA8。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use anyhow::{Context, Result, bail, ensure};

pub struct DecodedJpeg {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// MSB ファーストのビットリーダ（0xFF00 のバイトスタッフィングを処理）。
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bits: u32,
    nbits: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8], pos: usize) -> Self {
        Self {
            data,
            pos,
            bits: 0,
            nbits: 0,
        }
    }

    fn fill(&mut self) -> Result<()> {
        while self.nbits <= 24 {
            if self.pos >= self.data.len() {
                // パディング (EOI 手前) は 1 詰め扱い
                self.bits |= 0xFF << (24 - self.nbits);
                self.nbits += 8;
                continue;
            }
            let b = self.data[self.pos];
            if b == 0xFF {
                let next = self.data.get(self.pos + 1).copied().unwrap_or(0xD9);
                if next == 0x00 {
                    self.pos += 2; // スタッフィング
                } else {
                    // マーカー (RST/EOI): 消費せず 1 詰め
                    self.bits |= 0xFF << (24 - self.nbits);
                    self.nbits += 8;
                    continue;
                }
            } else {
                self.pos += 1;
            }
            self.bits |= (b as u32) << (24 - self.nbits);
            self.nbits += 8;
        }
        Ok(())
    }

    fn peek16(&mut self) -> Result<u16> {
        self.fill()?;
        Ok((self.bits >> 16) as u16)
    }

    fn consume(&mut self, n: u32) {
        self.bits <<= n;
        self.nbits -= n;
    }

    fn get_bits(&mut self, n: u32) -> Result<u32> {
        if n == 0 {
            return Ok(0);
        }
        self.fill()?;
        let v = self.bits >> (32 - n);
        self.consume(n);
        Ok(v)
    }

    /// RST マーカー境界でリセットする。
    fn sync_restart(&mut self) -> Result<()> {
        self.bits = 0;
        self.nbits = 0;
        // pos をマーカーまで進める
        while self.pos + 1 < self.data.len() {
            if self.data[self.pos] == 0xFF {
                let m = self.data[self.pos + 1];
                if (0xD0..=0xD7).contains(&m) {
                    self.pos += 2;
                    return Ok(());
                }
                if m == 0x00 {
                    self.pos += 2;
                    continue;
                }
                bail!("RST マーカーが見つかりません (found FF{m:02X})");
            }
            self.pos += 1;
        }
        bail!("RST マーカーの探索中にデータが尽きました");
    }
}

const FAST_BITS: u32 = 9;
const FAST_SIZE: usize = 1 << FAST_BITS;

/// ハフマン表: 9bit 直接参照テーブル + 10..=16bit 用 mincode/maxcode フォールバック。
struct Huffman {
    /// 上位 8bit = 符号長 (0 なら 10bit 以上/未登録)、下位 8bit = 値
    fast: [u16; FAST_SIZE],
    /// mincode/maxcode/valptr 方式 (ITU-T T.81 F.2.2.3)
    mincode: [i32; 17],
    maxcode: [i32; 17],
    valptr: [i32; 17],
    values: Vec<u8>,
}

impl Huffman {
    fn new(counts: &[u8; 16], values: Vec<u8>) -> Result<Self> {
        let mut left = 1i32;
        for &c in counts {
            left = (left << 1) - c as i32;
            ensure!(left >= 0, "DHT の符号割当が過剰です");
        }
        let mut fast = [0u16; FAST_SIZE];
        let mut mincode = [0i32; 17];
        let mut maxcode = [-1i32; 17];
        let mut valptr = [0i32; 17];
        let mut code = 0i32;
        let mut k = 0i32;
        for len in 1..=16usize {
            valptr[len] = k;
            mincode[len] = code;
            let cnt = counts[len - 1] as usize;
            if len <= FAST_BITS as usize {
                let shift = FAST_BITS as usize - len;
                for j in 0..cnt {
                    if let Some(&val) = values.get(k as usize + j) {
                        let base = ((code as usize) + j) << shift;
                        let fill = 1usize << shift;
                        let entry = ((len as u16) << 8) | (val as u16);
                        fast[base..base + fill].fill(entry);
                    }
                }
            }
            code += cnt as i32;
            k += cnt as i32;
            maxcode[len] = code - 1;
            code <<= 1;
        }
        Ok(Self {
            fast,
            mincode,
            maxcode,
            valptr,
            values,
        })
    }

    #[inline(always)]
    fn decode(&self, br: &mut BitReader) -> Result<u8> {
        let peek = br.peek16()?;
        let entry = self.fast[(peek >> (16 - FAST_BITS)) as usize];
        let fast_len = (entry >> 8) as u32;
        if fast_len != 0 {
            br.consume(fast_len);
            return Ok(entry as u8);
        }
        self.decode_slow(br, peek as i32)
    }

    #[cold]
    fn decode_slow(&self, br: &mut BitReader, peek: i32) -> Result<u8> {
        let mut code = 0i32;
        for len in (FAST_BITS as usize + 1)..=16usize {
            code = peek >> (16 - len);
            if self.maxcode[len] >= 0 && code <= self.maxcode[len] && code >= self.mincode[len] {
                br.consume(len as u32);
                let idx = (self.valptr[len] + code - self.mincode[len]) as usize;
                return self.values.get(idx).copied().context("ハフマン値が範囲外");
            }
        }
        bail!("不正なハフマン符号: {code:016b}");
    }
}

/// 符号付き振幅の拡張 (T.81 F.2.2.1 EXTEND)
fn extend(v: u32, n: u32) -> i32 {
    if n == 0 {
        return 0;
    }
    if v < (1 << (n - 1)) {
        v as i32 - (1 << n) + 1
    } else {
        v as i32
    }
}

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

/// `ZIGZAG` の行と列を入れ替えた位置。AVX2 の IDCT は係数ブロックを転置で受け取る
/// （行パスの入力がそのまま列ベクトルになり、転置 1 回ぶんを省ける）。
#[cfg(target_arch = "x86_64")]
const ZIGZAG_T: [usize; 64] = {
    let mut t = [0usize; 64];
    let mut k = 0;
    while k < 64 {
        t[k] = (ZIGZAG[k] % 8) * 8 + ZIGZAG[k] / 8;
        k += 1;
    }
    t
};

// 0.5 * cos(k * π / 16)
const IDCT_C1: f32 = 0.490_392_64;
const IDCT_C2: f32 = 0.461_939_77;
const IDCT_C3: f32 = 0.415_734_8;
const IDCT_C4: f32 = 0.353_553_4; // 0.5 / sqrt(2)
const IDCT_C5: f32 = 0.277_785_12;
const IDCT_C6: f32 = 0.191_341_72;
const IDCT_C7: f32 = 0.097_545_16;

#[inline(always)]
fn idct_1d([x0, x1, x2, x3, x4, x5, x6, x7]: [f32; 8]) -> [f32; 8] {
    if x1 == 0.0 && x2 == 0.0 && x3 == 0.0 && x4 == 0.0 && x5 == 0.0 && x6 == 0.0 && x7 == 0.0 {
        return [x0 * IDCT_C4; 8];
    }
    let t0 = (x0 + x4) * IDCT_C4;
    let t1 = (x0 - x4) * IDCT_C4;
    let t2 = x2 * IDCT_C2 + x6 * IDCT_C6;
    let t3 = x2 * IDCT_C6 - x6 * IDCT_C2;
    let e0 = t0 + t2;
    let e1 = t1 + t3;
    let e2 = t1 - t3;
    let e3 = t0 - t2;

    let o0 = x1 * IDCT_C1 + x3 * IDCT_C3 + x5 * IDCT_C5 + x7 * IDCT_C7;
    let o1 = x1 * IDCT_C3 - x3 * IDCT_C7 - x5 * IDCT_C1 - x7 * IDCT_C5;
    let o2 = x1 * IDCT_C5 - x3 * IDCT_C1 + x5 * IDCT_C7 + x7 * IDCT_C3;
    let o3 = x1 * IDCT_C7 - x3 * IDCT_C5 + x5 * IDCT_C3 - x7 * IDCT_C1;

    [
        e0 + o0,
        e1 + o1,
        e2 + o2,
        e3 + o3,
        e3 - o3,
        e2 - o2,
        e1 - o1,
        e0 - o0,
    ]
}

/// 8x8 逆 DCT（偶奇対称バタフライ分解 + 全 AC ゼロ短絡）。
///
/// 短絡は「入力 1..7 がすべて ±0」のときの完全計算と ±0 の符号しか違わないので、
/// レベルシフト・クランプ後の u8 は短絡しない AVX2 版と一致する。
fn idct8x8(block: &[f32; 64], out: &mut [f32; 64]) {
    let mut tmp = [0f32; 64];
    for y in 0..8 {
        let b = y * 8;
        let r = idct_1d([
            block[b],
            block[b + 1],
            block[b + 2],
            block[b + 3],
            block[b + 4],
            block[b + 5],
            block[b + 6],
            block[b + 7],
        ]);
        tmp[b..b + 8].copy_from_slice(&r);
    }
    for x in 0..8 {
        let c = idct_1d([
            tmp[x],
            tmp[8 + x],
            tmp[16 + x],
            tmp[24 + x],
            tmp[32 + x],
            tmp[40 + x],
            tmp[48 + x],
            tmp[56 + x],
        ]);
        for y in 0..8 {
            out[y * 8 + x] = c[y];
        }
    }
}

/// 係数ブロックが DC だけのとき（行パス・列パスとも短絡して全画素が同値）の画素値。
fn dc_only_pixel(dc: f32) -> u8 {
    level_shift(dc * IDCT_C4 * IDCT_C4)
}

fn level_shift(v: f32) -> u8 {
    (v + 128.0).clamp(0.0, 255.0) as u8
}

fn ycbcr_to_rgba(y: u8, cb: u8, cr: u8) -> [u8; 4] {
    let yy = y as f32;
    let cb = cb as f32 - 128.0;
    let cr = cr as f32 - 128.0;
    [
        (yy + 1.402 * cr).clamp(0.0, 255.0) as u8,
        (yy - 0.344136 * cb - 0.714136 * cr).clamp(0.0, 255.0) as u8,
        (yy + 1.772 * cb).clamp(0.0, 255.0) as u8,
        255,
    ]
}

/// 1 行ぶんの YCbCr → RGBA。`half` ならクロマは水平半分解像度（最近傍で倍化）。
fn convert_row(
    y_row: &[u8],
    cb_row: &[u8],
    cr_row: &[u8],
    dst: &mut [[u8; 4]],
    half: bool,
    simd: bool,
) {
    #[cfg(target_arch = "x86_64")]
    if simd {
        // SAFETY: `simd` は AVX2 を検出したときだけ true になる（`decode_into_impl`）。
        unsafe { avx2::convert_row(y_row, cb_row, cr_row, dst, half) };
        return;
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = simd;
    for (px, d) in dst.iter_mut().enumerate() {
        let cx = if half { px >> 1 } else { px };
        *d = ycbcr_to_rgba(y_row[px], cb_row[cx], cr_row[cx]);
    }
}

#[derive(Clone, Copy, Default)]
struct Component {
    id: u8,
    h: usize,
    v: usize,
    tq: usize,
    /// SOS で指定される DC/AC ハフマン表番号
    td: usize,
    ta: usize,
    dc_pred: i32,
}

/// デコードを受け付ける最大画素数（8192x8192。RGBA 出力で 256MB）。SOF の 16bit 幅・高さが
/// 申告するだけで 4G 画素ぶんのプレーンを確保させない。
const MAX_PIXELS: usize = 1 << 26;

pub fn decode(data: &[u8]) -> Result<DecodedJpeg> {
    let mut rgba = Vec::new();
    let (width, height) = decode_into(data, &mut rgba)?;
    Ok(DecodedJpeg {
        width,
        height,
        rgba,
    })
}

pub fn decode_into(data: &[u8], rgba: &mut Vec<u8>) -> Result<(u32, u32)> {
    decode_into_impl(data, rgba, true, Parallel::for_host())
}

/// `allow_simd` が false ならスカラー経路だけを使う（SIMD 経路との差分テスト用）。`par` が許す大きさの画像は
/// リスタート区間のデコードと色変換を並列化する（`Parallel::OFF` で逐次。差分テスト用）。
fn decode_into_impl(
    data: &[u8],
    rgba: &mut Vec<u8>,
    allow_simd: bool,
    par: Parallel,
) -> Result<(u32, u32)> {
    ensure!(
        data.len() > 4 && data[0] == 0xFF && data[1] == 0xD8,
        "JPEG SOI がありません"
    );

    let mut qt: [[u16; 64]; 4] = [[0; 64]; 4];
    let mut dc_tables: Vec<Option<Huffman>> = (0..4).map(|_| None).collect();
    let mut ac_tables: Vec<Option<Huffman>> = (0..4).map(|_| None).collect();
    let mut comps: Vec<Component> = Vec::new();
    let (mut width, mut height) = (0usize, 0usize);
    let mut restart_interval = 0usize;

    let mut pos = 2usize;
    loop {
        ensure!(pos + 4 <= data.len(), "マーカーの途中でデータが尽きました");
        ensure!(data[pos] == 0xFF, "マーカーが同期していません");
        let marker = data[pos + 1];
        pos += 2;
        if marker == 0xD9 {
            bail!("画像データの前に EOI が現れました");
        }
        let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        ensure!(len >= 2 && pos + len <= data.len(), "セグメント長が不正");
        let seg = &data[pos + 2..pos + len];
        let seg_end = pos + len;

        match marker {
            0xDB => {
                // DQT
                let mut p = 0;
                while p < seg.len() {
                    let pq = seg[p] >> 4;
                    let tq = (seg[p] & 15) as usize;
                    ensure!(tq < 4, "量子化テーブル番号が不正");
                    p += 1;
                    let need = if pq == 0 { 64 } else { 128 };
                    ensure!(p + need <= seg.len(), "DQT が短すぎます");
                    for i in 0..64 {
                        if pq == 0 {
                            qt[tq][i] = seg[p + i] as u16;
                        } else {
                            qt[tq][i] = u16::from_be_bytes([seg[p + 2 * i], seg[p + 2 * i + 1]]);
                        }
                    }
                    p += if pq == 0 { 64 } else { 128 };
                }
            }
            0xC4 => {
                // DHT
                let mut p = 0;
                while p + 17 <= seg.len() {
                    let class = seg[p] >> 4;
                    let id = (seg[p] & 15) as usize;
                    ensure!(id < 4, "ハフマン表番号が不正");
                    let mut counts = [0u8; 16];
                    counts.copy_from_slice(&seg[p + 1..p + 17]);
                    let total: usize = counts.iter().map(|&c| c as usize).sum();
                    ensure!(p + 17 + total <= seg.len(), "DHT が短すぎます");
                    let values = seg[p + 17..p + 17 + total].to_vec();
                    let table = Huffman::new(&counts, values)?;
                    if class == 0 {
                        dc_tables[id] = Some(table);
                    } else {
                        ac_tables[id] = Some(table);
                    }
                    p += 17 + total;
                }
            }
            0xC0 => {
                // SOF0 (baseline)
                ensure!(seg.len() >= 6, "SOF が短すぎます");
                ensure!(seg[0] == 8, "ビット精度 {} は非対応", seg[0]);
                height = u16::from_be_bytes([seg[1], seg[2]]) as usize;
                width = u16::from_be_bytes([seg[3], seg[4]]) as usize;
                let n = seg[5] as usize;
                ensure!(n == 1 || n == 3, "コンポーネント数 {n} は非対応");
                ensure!(
                    seg.len() >= 6 + n * 3,
                    "SOF のコンポーネント記述が短すぎます"
                );
                comps.clear();
                for c in 0..n {
                    let b = &seg[6 + c * 3..9 + c * 3];
                    let (h, v, tq) = ((b[1] >> 4) as usize, (b[1] & 15) as usize, b[2] as usize);
                    ensure!(
                        (1..=4).contains(&h) && (1..=4).contains(&v),
                        "サンプリング比が不正"
                    );
                    ensure!(tq < 4, "量子化テーブル番号が不正");
                    comps.push(Component {
                        id: b[0],
                        h,
                        v,
                        tq,
                        ..Default::default()
                    });
                }
            }
            0xC1 | 0xC2 | 0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => {
                bail!(
                    "非対応の JPEG 形式 (SOF{:X})。ベースラインのみ対応",
                    marker & 0x0F
                );
            }
            0xDD => {
                ensure!(seg.len() >= 2, "DRI が短すぎます");
                restart_interval = u16::from_be_bytes([seg[0], seg[1]]) as usize;
            }
            0xDA => {
                // SOS
                ensure!(!seg.is_empty(), "SOS が短すぎます");
                let ns = seg[0] as usize;
                ensure!(ns == comps.len(), "SOS のコンポーネント数が不一致");
                ensure!(seg.len() > ns * 2, "SOS が短すぎます");
                for s in 0..ns {
                    let cid = seg[1 + s * 2];
                    let tables = seg[2 + s * 2];
                    let comp = comps
                        .iter_mut()
                        .find(|c| c.id == cid)
                        .context("SOS のコンポーネント ID が不明")?;
                    comp.td = (tables >> 4) as usize;
                    comp.ta = (tables & 15) as usize;
                    ensure!(comp.td < 4 && comp.ta < 4, "ハフマン表番号が不正");
                }
                // エントロピー符号化データ本体をデコード
                let hdr = ScanHeader {
                    width,
                    height,
                    comps: &comps,
                    qt: &qt,
                    dc_tables: &dc_tables,
                    ac_tables: &ac_tables,
                    restart_interval,
                };
                return decode_scan(data, seg_end, &hdr, rgba, simd_enabled(allow_simd), par);
            }
            _ => {} // APPn / COM 等は無視
        }
        pos = seg_end;
    }
}

fn simd_enabled(allow_simd: bool) -> bool {
    #[cfg(target_arch = "x86_64")]
    return allow_simd && is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    return {
        let _ = allow_simd;
        false
    };
}

/// 並列デコードに切り替える最小画素数。これより小さい画像はスレッド生成の方が高くつく。
const PAR_MIN_PIXELS: usize = 1 << 19;

/// 並列化の設定。`threads` は呼び出し元を含む本数で、1 以下なら逐次。
#[derive(Clone, Copy)]
struct Parallel {
    min_pixels: usize,
    threads: usize,
}

impl Parallel {
    #[cfg(test)]
    const OFF: Self = Self {
        min_pixels: usize::MAX,
        threads: 1,
    };

    fn for_host() -> Self {
        Self {
            min_pixels: PAR_MIN_PIXELS,
            threads: worker_threads(),
        }
    }
}

/// 並列に使うスレッド数（呼び出し元を含む）。
fn worker_threads() -> usize {
    static N: OnceLock<usize> = OnceLock::new();
    *N.get_or_init(|| {
        std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(8)
    })
}

/// `jobs` を先頭から順に取り出して `threads` 本（呼び出し元を含む）で処理する。スレッドを作れなくても
/// 呼び出し元がすべて処理するので、結果は常に完結する。
fn run_parallel<T: Send>(threads: usize, mut jobs: Vec<T>, work: impl Fn(T) + Sync) {
    jobs.reverse();
    let queue = Mutex::new(jobs);
    let drain = || {
        loop {
            let job = queue.lock().unwrap_or_else(|e| e.into_inner()).pop();
            match job {
                Some(job) => work(job),
                None => break,
            }
        }
    };
    std::thread::scope(|s| {
        for _ in 1..threads {
            if std::thread::Builder::new().spawn_scoped(s, drain).is_err() {
                break;
            }
        }
        drain();
    });
}

/// コンポーネントごとの出力プレーンへ複数スレッドが書き込むための共有ハンドル。
/// 各 MCU は 1 つのスレッドだけがデコードし、MCU ごとの 8x8 ブロックの書き込み先は互いに素なので、
/// 書き込みが重なることはない。
struct SharedPlanes<'a> {
    planes: Vec<(*mut u8, usize)>,
    _borrow: std::marker::PhantomData<&'a mut [Vec<u8>]>,
}

// SAFETY: 下記 `put_block` の契約（同じ領域へ同時に書かない）を呼び出し側が守る。
unsafe impl Sync for SharedPlanes<'_> {}

impl<'a> SharedPlanes<'a> {
    fn new(planes: &'a mut [Vec<u8>]) -> Self {
        Self {
            planes: planes
                .iter_mut()
                .map(|p| (p.as_mut_ptr(), p.len()))
                .collect(),
            _borrow: std::marker::PhantomData,
        }
    }

    /// プレーン `ci`（行幅 `plane_w`）の (`ox`, `oy`) を左上とする 8x8 ブロックを書く。
    ///
    /// # Safety
    /// 同じブロック領域へ同時に書く他スレッドがないこと。
    unsafe fn put_block(&self, ci: usize, plane_w: usize, ox: usize, oy: usize, px: &[u8; 64]) {
        let (ptr, len) = self.planes[ci];
        for (y, src) in px.as_chunks::<8>().0.iter().enumerate() {
            let row = (oy + y) * plane_w + ox;
            assert!(row + 8 <= len, "ブロックがプレーン範囲外");
            // SAFETY: 範囲は上で検査済み。書き込みの排他は呼び出し側の契約。
            unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), ptr.add(row), 8) };
        }
    }
}

/// スキャンデコードに必要な読み取り専用テーブル群。
struct ScanTables<'a> {
    qt: &'a [[u16; 64]; 4],
    dc_tables: &'a [Option<Huffman>],
    ac_tables: &'a [Option<Huffman>],
    mcus_x: usize,
    simd: bool,
}

/// MCU 番号 `mcus` の範囲をデコードしてプレーンへ書く。`restart_interval > 0` のとき、範囲内の
/// リスタート境界（`mcu % restart_interval == 0`、範囲先頭を除く）でビットリーダを RST に同期し、
/// DC 予測値を 0 に戻す。範囲先頭は呼び出し側が DC 予測 0 の `comps` と RST 直後のリーダを渡す。
fn decode_mcu_range(
    t: &ScanTables,
    comps: &mut [Component],
    br: &mut BitReader,
    mcus: std::ops::Range<usize>,
    restart_interval: usize,
    planes: &SharedPlanes,
) -> Result<()> {
    let mut block = [0f32; 64];
    let mut pixels = [0u8; 64];
    #[cfg(target_arch = "x86_64")]
    let zigzag = if t.simd { &ZIGZAG_T } else { &ZIGZAG };
    #[cfg(not(target_arch = "x86_64"))]
    let zigzag = &ZIGZAG;

    let first = mcus.start;
    for mcu in mcus {
        let (my, mx) = (mcu / t.mcus_x, mcu % t.mcus_x);
        if restart_interval > 0 && mcu > first && mcu.is_multiple_of(restart_interval) {
            br.sync_restart()?;
            for c in comps.iter_mut() {
                c.dc_pred = 0;
            }
        }

        for (ci, comp) in comps.iter_mut().enumerate() {
            let dc = t.dc_tables[comp.td]
                .as_ref()
                .context("DC ハフマン表がありません")?;
            let ac = t.ac_tables[comp.ta]
                .as_ref()
                .context("AC ハフマン表がありません")?;
            let q = &t.qt[comp.tq];
            let plane_w = t.mcus_x * comp.h * 8;

            for by in 0..comp.v {
                for bx in 0..comp.h {
                    // --- 1 ブロックのデコード ---
                    block.fill(0.0);
                    // DC
                    let cat = dc.decode(br)? as u32;
                    ensure!(cat <= 11, "DC カテゴリが不正");
                    let diff = extend(br.get_bits(cat)?, cat);
                    comp.dc_pred = comp.dc_pred.wrapping_add(diff);
                    block[0] = comp.dc_pred as f32 * q[0] as f32;
                    // AC
                    let mut has_ac = false;
                    let mut k = 1usize;
                    while k < 64 {
                        let rs = ac.decode(br)?;
                        let r = (rs >> 4) as usize;
                        let s = (rs & 15) as u32;
                        if s == 0 {
                            if r == 15 {
                                k += 16; // ZRL
                                continue;
                            }
                            break; // EOB
                        }
                        k += r;
                        ensure!(k < 64, "AC 係数が範囲外");
                        let v = extend(br.get_bits(s)?, s);
                        block[zigzag[k]] = v as f32 * q[k] as f32;
                        has_ac = true;
                        k += 1;
                    }
                    if has_ac {
                        idct_block(&block, &mut pixels, t.simd);
                    } else {
                        pixels.fill(dc_only_pixel(block[0]));
                    }
                    let ox = (mx * comp.h + bx) * 8;
                    let oy = (my * comp.v + by) * 8;
                    // SAFETY: この MCU を書くのはこの呼び出しだけ（MCU 範囲は呼び出し間で互いに素）。
                    unsafe { planes.put_block(ci, plane_w, ox, oy, &pixels) };
                }
            }
        }
    }
    Ok(())
}

/// エントロピー符号化データを事前に走査してリスタート区間 `(開始, 終端)` のバイト範囲を返す。
/// 各区間は独立にデコードできる（DC 予測は区間先頭で 0）。マーカー数が期待（`segments - 1`）と
/// 合わない・RST 以外のマーカーが混ざる等、逐次デコードと同じ解釈にできないときは `None`
/// （呼び出し側は逐次デコードにフォールバックし、従来通りのエラーを返す）。
fn scan_restart_segments(
    data: &[u8],
    scan_start: usize,
    segments: usize,
) -> Option<Vec<(usize, usize)>> {
    let mut out = Vec::with_capacity(segments);
    let mut seg_start = scan_start;
    let mut pos = scan_start;
    while out.len() + 1 < segments {
        pos += data.get(pos..)?.iter().position(|&b| b == 0xFF)?;
        match *data.get(pos + 1)? {
            0x00 => pos += 2,
            0xD0..=0xD7 => {
                out.push((seg_start, pos));
                pos += 2;
                seg_start = pos;
            }
            _ => return None,
        }
    }
    out.push((seg_start, data.len()));
    Some(out)
}

/// 画素プレーンから RGBA への変換（クロマは最近傍アップサンプル）。行ごとに独立なので行バンドで並列化できる。
struct Convert<'a> {
    planes: &'a [Vec<u8>],
    comps: &'a [Component],
    hmax: usize,
    vmax: usize,
    mcus_x: usize,
    width: usize,
    simd: bool,
}

impl Convert<'_> {
    /// 画像の `first_row` 行目から `dst.len() / width` 行ぶんを `dst` へ書く。
    fn rows(&self, first_row: usize, dst: &mut [[u8; 4]]) {
        let (comps, planes, width) = (self.comps, self.planes, self.width);
        let (hmax, vmax, simd) = (self.hmax, self.vmax, self.simd);
        let rows = dst.len() / width;
        if comps.len() == 1 {
            let plane_w = self.mcus_x * comps[0].h * 8;
            let plane = &planes[0];
            for r in 0..rows {
                let y = first_row + r;
                let src_row = &plane[y * plane_w..y * plane_w + width];
                let dst_row = &mut dst[r * width..(r + 1) * width];
                for (d, &g) in dst_row.iter_mut().zip(src_row) {
                    *d = [g, g, g, 255];
                }
            }
            return;
        }
        let yw = self.mcus_x * comps[0].h * 8;
        let cbw = self.mcus_x * comps[1].h * 8;
        let crw = self.mcus_x * comps[2].h * 8;
        let p_y = &planes[0];
        let p_cb = &planes[1];
        let p_cr = &planes[2];
        let is_444 = comps[0].h == hmax
            && comps[0].v == vmax
            && comps[1].h == hmax
            && comps[1].v == vmax
            && comps[2].h == hmax
            && comps[2].v == vmax;
        let is_420 = hmax == 2
            && vmax == 2
            && comps[0].h == 2
            && comps[0].v == 2
            && comps[1].h == 1
            && comps[1].v == 1
            && comps[2].h == 1
            && comps[2].v == 1;
        for r in 0..rows {
            let py = first_row + r;
            let dst_row = &mut dst[r * width..(r + 1) * width];
            if is_444 {
                let y_row = &p_y[py * yw..py * yw + width];
                let cb_row = &p_cb[py * cbw..py * cbw + width];
                let cr_row = &p_cr[py * crw..py * crw + width];
                convert_row(y_row, cb_row, cr_row, dst_row, false, simd);
            } else if is_420 {
                let y_row = &p_y[py * yw..py * yw + width];
                let cy = py >> 1;
                let cb_row = &p_cb[cy * cbw..];
                let cr_row = &p_cr[cy * crw..];
                convert_row(y_row, cb_row, cr_row, dst_row, true, simd);
            } else {
                let ly = py * comps[0].v / vmax;
                let cy = py * comps[1].v / vmax;
                let cy2 = py * comps[2].v / vmax;
                let y_row = &p_y[ly * yw..];
                let cb_row = &p_cb[cy * cbw..];
                let cr_row = &p_cr[cy2 * crw..];
                for (px, d) in dst_row.iter_mut().enumerate() {
                    let lx = px * comps[0].h / hmax;
                    let cx = px * comps[1].h / hmax;
                    let cx2 = px * comps[2].h / hmax;
                    *d = ycbcr_to_rgba(y_row[lx], cb_row[cx], cr_row[cx2]);
                }
            }
        }
    }
}

struct ScanHeader<'a> {
    width: usize,
    height: usize,
    comps: &'a [Component],
    qt: &'a [[u16; 64]; 4],
    dc_tables: &'a [Option<Huffman>],
    ac_tables: &'a [Option<Huffman>],
    restart_interval: usize,
}

struct RestartSegments<'a> {
    ranges: &'a [(usize, usize)],
    interval: usize,
    total_mcus: usize,
}

fn decode_scan(
    data: &[u8],
    scan_start: usize,
    hdr: &ScanHeader,
    rgba: &mut Vec<u8>,
    simd: bool,
    par: Parallel,
) -> Result<(u32, u32)> {
    let (width, height, restart_interval) = (hdr.width, hdr.height, hdr.restart_interval);
    ensure!(width > 0 && height > 0, "画像サイズが不正");
    ensure!(
        width * height <= MAX_PIXELS,
        "画像が大きすぎます: {width}x{height}"
    );
    let comps: Vec<Component> = hdr.comps.to_vec();
    let hmax = comps.iter().map(|c| c.h).max().unwrap_or(1);
    let vmax = comps.iter().map(|c| c.v).max().unwrap_or(1);
    ensure!(
        (1..=4).contains(&hmax) && (1..=4).contains(&vmax),
        "サンプリング比が不正"
    );

    let mcu_w = hmax * 8;
    let mcu_h = vmax * 8;
    let mcus_x = width.div_ceil(mcu_w);
    let mcus_y = height.div_ceil(mcu_h);
    let total_mcus = mcus_x * mcus_y;
    let threads = if width * height >= par.min_pixels {
        par.threads
    } else {
        1
    };

    // コンポーネントごとのプレーン（MCU グリッドに切り上げたサイズ）
    let mut planes: Vec<Vec<u8>> = comps
        .iter()
        .map(|c| vec![0u8; (mcus_x * c.h * 8) * (mcus_y * c.v * 8)])
        .collect();

    let tables = ScanTables {
        qt: hdr.qt,
        dc_tables: hdr.dc_tables,
        ac_tables: hdr.ac_tables,
        mcus_x,
        simd,
    };
    {
        let shared = SharedPlanes::new(&mut planes);
        // リスタート間隔つきで十分大きい画像は、区間ごとに並列デコードする。
        let segments = (threads > 1 && restart_interval > 0 && total_mcus > restart_interval)
            .then(|| scan_restart_segments(data, scan_start, total_mcus.div_ceil(restart_interval)))
            .flatten();
        if let Some(ranges) = segments {
            let segs = RestartSegments {
                ranges: &ranges,
                interval: restart_interval,
                total_mcus,
            };
            decode_segments_parallel(data, &segs, &tables, &comps, &shared, threads)?;
        } else {
            let mut comps = comps.clone();
            let mut br = BitReader::new(data, scan_start);
            decode_mcu_range(
                &tables,
                &mut comps,
                &mut br,
                0..total_mcus,
                restart_interval,
                &shared,
            )?;
        }
    }

    // YCbCr → RGBA（クロマは最近傍アップサンプル）
    rgba.clear();
    rgba.resize(width * height * 4, 255);
    let dst_pixels = rgba.as_chunks_mut::<4>().0;
    let convert = Convert {
        planes: &planes,
        comps: &comps,
        hmax,
        vmax,
        mcus_x,
        width,
        simd,
    };
    if threads > 1 {
        let rows_per_band = height.div_ceil(threads * 2).max(8);
        let bands: Vec<(usize, &mut [[u8; 4]])> = dst_pixels
            .chunks_mut(rows_per_band * width)
            .enumerate()
            .map(|(i, band)| (i * rows_per_band, band))
            .collect();
        run_parallel(threads, bands, |(first_row, band)| {
            convert.rows(first_row, band)
        });
    } else {
        convert.rows(0, dst_pixels);
    }

    Ok((width as u32, height as u32))
}

/// リスタート区間を複数スレッドでデコードする。区間 `i` は MCU `i * ri ..` から始まり、
/// DC 予測 0・RST 直後のビットリーダで独立にデコードできる。失敗は区間番号が最小のものを返す
/// （区間は昇順に取り出されるので、逐次デコードが最初に報告するエラーと一致する）。
fn decode_segments_parallel(
    data: &[u8],
    segments: &RestartSegments,
    tables: &ScanTables,
    comps: &[Component],
    planes: &SharedPlanes,
    threads: usize,
) -> Result<()> {
    let ranges = segments.ranges;
    let per_job = ranges.len().div_ceil(threads * 4).max(1);
    let jobs: Vec<std::ops::Range<usize>> = (0..ranges.len())
        .step_by(per_job)
        .map(|s| s..(s + per_job).min(ranges.len()))
        .collect();
    let first_error: Mutex<Option<(usize, anyhow::Error)>> = Mutex::new(None);
    // 記録済みの最小失敗区間番号。これより小さい区間は他スレッドの先行失敗で打ち切らない
    // （逐次デコードが最初に報告するエラーと常に一致させるため）。
    let failed_seg = AtomicUsize::new(usize::MAX);
    run_parallel(threads, jobs, |job| {
        if job.start >= failed_seg.load(Ordering::Relaxed) {
            return;
        }
        for s in job {
            if s >= failed_seg.load(Ordering::Relaxed) {
                return;
            }
            let (start, end) = ranges[s];
            let mut comps = comps.to_vec();
            let mut br = BitReader::new(&data[start..end], 0);
            let mcus =
                s * segments.interval..((s + 1) * segments.interval).min(segments.total_mcus);
            if let Err(e) = decode_mcu_range(tables, &mut comps, &mut br, mcus, 0, planes) {
                let mut slot = first_error.lock().unwrap_or_else(|e| e.into_inner());
                if slot.as_ref().is_none_or(|(i, _)| s < *i) {
                    *slot = Some((s, e));
                }
                failed_seg.fetch_min(s, Ordering::Relaxed);
                return;
            }
        }
    });
    match first_error.into_inner().unwrap_or_else(|e| e.into_inner()) {
        Some((_, e)) => Err(e),
        None => Ok(()),
    }
}

/// AC を含む係数ブロックの逆 DCT + レベルシフト。`simd` のとき `block` は転置配置（`ZIGZAG_T`）。
fn idct_block(block: &[f32; 64], out: &mut [u8; 64], simd: bool) {
    #[cfg(target_arch = "x86_64")]
    if simd {
        // SAFETY: `simd` は AVX2 を検出したときだけ true になる（`decode_into_impl`）。
        unsafe { avx2::idct8x8_u8(block, out) };
        return;
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = simd;
    let mut pixels = [0f32; 64];
    idct8x8(block, &mut pixels);
    for (d, &p) in out.iter_mut().zip(&pixels) {
        *d = level_shift(p);
    }
}

/// スカラー版と同じ演算順の f32 演算（FMA 融合なし）で 8 列/8 行を並列に処理する。
#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::*;

    use super::{IDCT_C1, IDCT_C2, IDCT_C3, IDCT_C4, IDCT_C5, IDCT_C6, IDCT_C7};
    use crate::x86::{load64, load256_f32, store256};

    #[inline]
    #[target_feature(enable = "avx2")]
    fn idct_1d(x: [__m256; 8]) -> [__m256; 8] {
        let c = |v: f32| _mm256_set1_ps(v);
        let mul = |a: __m256, k: f32| _mm256_mul_ps(a, c(k));
        let t0 = mul(_mm256_add_ps(x[0], x[4]), IDCT_C4);
        let t1 = mul(_mm256_sub_ps(x[0], x[4]), IDCT_C4);
        let t2 = _mm256_add_ps(mul(x[2], IDCT_C2), mul(x[6], IDCT_C6));
        let t3 = _mm256_sub_ps(mul(x[2], IDCT_C6), mul(x[6], IDCT_C2));
        let e0 = _mm256_add_ps(t0, t2);
        let e1 = _mm256_add_ps(t1, t3);
        let e2 = _mm256_sub_ps(t1, t3);
        let e3 = _mm256_sub_ps(t0, t2);
        let o0 = _mm256_add_ps(
            _mm256_add_ps(
                _mm256_add_ps(mul(x[1], IDCT_C1), mul(x[3], IDCT_C3)),
                mul(x[5], IDCT_C5),
            ),
            mul(x[7], IDCT_C7),
        );
        let o1 = _mm256_sub_ps(
            _mm256_sub_ps(
                _mm256_sub_ps(mul(x[1], IDCT_C3), mul(x[3], IDCT_C7)),
                mul(x[5], IDCT_C1),
            ),
            mul(x[7], IDCT_C5),
        );
        let o2 = _mm256_add_ps(
            _mm256_add_ps(
                _mm256_sub_ps(mul(x[1], IDCT_C5), mul(x[3], IDCT_C1)),
                mul(x[5], IDCT_C7),
            ),
            mul(x[7], IDCT_C3),
        );
        let o3 = _mm256_sub_ps(
            _mm256_add_ps(
                _mm256_sub_ps(mul(x[1], IDCT_C7), mul(x[3], IDCT_C5)),
                mul(x[5], IDCT_C3),
            ),
            mul(x[7], IDCT_C1),
        );
        [
            _mm256_add_ps(e0, o0),
            _mm256_add_ps(e1, o1),
            _mm256_add_ps(e2, o2),
            _mm256_add_ps(e3, o3),
            _mm256_sub_ps(e3, o3),
            _mm256_sub_ps(e2, o2),
            _mm256_sub_ps(e1, o1),
            _mm256_sub_ps(e0, o0),
        ]
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn transpose(r: [__m256; 8]) -> [__m256; 8] {
        let t0 = _mm256_unpacklo_ps(r[0], r[1]);
        let t1 = _mm256_unpackhi_ps(r[0], r[1]);
        let t2 = _mm256_unpacklo_ps(r[2], r[3]);
        let t3 = _mm256_unpackhi_ps(r[2], r[3]);
        let t4 = _mm256_unpacklo_ps(r[4], r[5]);
        let t5 = _mm256_unpackhi_ps(r[4], r[5]);
        let t6 = _mm256_unpacklo_ps(r[6], r[7]);
        let t7 = _mm256_unpackhi_ps(r[6], r[7]);
        let s0 = _mm256_shuffle_ps::<0x44>(t0, t2);
        let s1 = _mm256_shuffle_ps::<0xEE>(t0, t2);
        let s2 = _mm256_shuffle_ps::<0x44>(t1, t3);
        let s3 = _mm256_shuffle_ps::<0xEE>(t1, t3);
        let s4 = _mm256_shuffle_ps::<0x44>(t4, t6);
        let s5 = _mm256_shuffle_ps::<0xEE>(t4, t6);
        let s6 = _mm256_shuffle_ps::<0x44>(t5, t7);
        let s7 = _mm256_shuffle_ps::<0xEE>(t5, t7);
        [
            _mm256_permute2f128_ps::<0x20>(s0, s4),
            _mm256_permute2f128_ps::<0x20>(s1, s5),
            _mm256_permute2f128_ps::<0x20>(s2, s6),
            _mm256_permute2f128_ps::<0x20>(s3, s7),
            _mm256_permute2f128_ps::<0x31>(s0, s4),
            _mm256_permute2f128_ps::<0x31>(s1, s5),
            _mm256_permute2f128_ps::<0x31>(s2, s6),
            _mm256_permute2f128_ps::<0x31>(s3, s7),
        ]
    }

    /// レベルシフト + [0, 255] クランプ + 切り捨て（スカラー版 `level_shift` と同じ）。
    #[inline]
    #[target_feature(enable = "avx2")]
    fn level_shift(v: __m256) -> __m256i {
        let v = _mm256_add_ps(v, _mm256_set1_ps(128.0));
        let v = _mm256_min_ps(_mm256_max_ps(v, _mm256_setzero_ps()), _mm256_set1_ps(255.0));
        _mm256_cvttps_epi32(v)
    }

    /// 4 行（各 8 個の i32、値域 0..=255）を行順の 32 バイトへ詰める。
    #[inline]
    #[target_feature(enable = "avx2")]
    fn pack_rows(r: &[__m256i]) -> __m256i {
        let p01 = _mm256_packs_epi32(r[0], r[1]);
        let p23 = _mm256_packs_epi32(r[2], r[3]);
        let bytes = _mm256_packus_epi16(p01, p23);
        _mm256_permutevar8x32_epi32(bytes, _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7))
    }

    /// `block` は転置配置（`block[x * 8 + y]`）の係数。`out` は行順の画素。
    #[target_feature(enable = "avx2")]
    pub(super) fn idct8x8_u8(block: &[f32; 64], out: &mut [u8; 64]) {
        let (cols, _) = block.as_chunks::<8>();
        let x: [__m256; 8] = std::array::from_fn(|k| load256_f32(&cols[k]));
        // 行パス: レーン = 行。出力 r[j] は中間結果の列 j。
        let r = idct_1d(x);
        // 列パス: 中間結果の行 k をレーン = 列で並べ、出力 o[m] が出力の行 m になる。
        let o = idct_1d(transpose(r));
        let px = o.map(|v| level_shift(v));
        let (halves, _) = out.as_chunks_mut::<32>();
        store256(&mut halves[0], pack_rows(&px[..4]));
        store256(&mut halves[1], pack_rows(&px[4..]));
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn widen8(v: __m128i) -> __m256 {
        _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(v))
    }

    /// 8 画素ぶんの YCbCr → RGBA（スカラー版 `ycbcr_to_rgba` と同じ演算順）。
    #[inline]
    #[target_feature(enable = "avx2")]
    fn ycbcr8(y: __m256, cb: __m256, cr: __m256) -> __m256i {
        let c = |v: f32| _mm256_set1_ps(v);
        let cb = _mm256_sub_ps(cb, c(128.0));
        let cr = _mm256_sub_ps(cr, c(128.0));
        let clamp = |v: __m256| {
            _mm256_cvttps_epi32(_mm256_min_ps(
                _mm256_max_ps(v, _mm256_setzero_ps()),
                c(255.0),
            ))
        };
        let r = clamp(_mm256_add_ps(y, _mm256_mul_ps(c(1.402), cr)));
        let g = clamp(_mm256_sub_ps(
            _mm256_sub_ps(y, _mm256_mul_ps(c(0.344136), cb)),
            _mm256_mul_ps(c(0.714136), cr),
        ));
        let b = clamp(_mm256_add_ps(y, _mm256_mul_ps(c(1.772), cb)));
        let rgb = _mm256_or_si256(
            _mm256_or_si256(r, _mm256_slli_epi32::<8>(g)),
            _mm256_slli_epi32::<16>(b),
        );
        _mm256_or_si256(rgb, _mm256_set1_epi32(0xFF00_0000u32 as i32))
    }

    #[target_feature(enable = "avx2")]
    pub(super) fn convert_row(
        y_row: &[u8],
        cb_row: &[u8],
        cr_row: &[u8],
        dst: &mut [[u8; 4]],
        half: bool,
    ) {
        let dup = _mm256_setr_epi32(0, 0, 1, 1, 2, 2, 3, 3);
        let half8 = |row: &[u8], x: usize| {
            let w = u32::from_le_bytes(row[x / 2..x / 2 + 4].try_into().unwrap());
            let v = _mm256_cvtepu8_epi32(_mm_cvtsi32_si128(w as i32));
            _mm256_cvtepi32_ps(_mm256_permutevar8x32_epi32(v, dup))
        };
        let full8 = |row: &[u8], x: usize| widen8(load64(row[x..x + 8].try_into().unwrap()));
        let (groups, _) = dst.as_chunks_mut::<8>();
        let n = groups.len() * 8;
        for (i, group) in groups.iter_mut().enumerate() {
            let x = i * 8;
            let yv = full8(y_row, x);
            let (cb, cr) = if half {
                (half8(cb_row, x), half8(cr_row, x))
            } else {
                (full8(cb_row, x), full8(cr_row, x))
            };
            let out: &mut [u8; 32] = group.as_flattened_mut().try_into().unwrap();
            store256(out, ycbcr8(yv, cb, cr));
        }
        for (px, d) in dst.iter_mut().enumerate().skip(n) {
            let cx = if half { px >> 1 } else { px };
            *d = super::ycbcr_to_rgba(y_row[px], cb_row[cx], cr_row[cx]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;

    /// image クレートでエンコードし、自作デコーダと image クレートのデコードを
    /// 誤差許容つきで比較する（JPEG はデコーダ間で丸めが異なるため完全一致しない）。
    fn roundtrip(w: u32, h: u32, rgb: &[u8], quality: u8, max_diff: i32, mean_limit: f64) {
        let mut jpg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpg, quality)
            .encode(rgb, w, h, image::ExtendedColorType::Rgb8)
            .unwrap();
        let ours = decode(&jpg).unwrap();
        let theirs = image::load_from_memory(&jpg).unwrap().to_rgba8();
        assert_eq!((ours.width, ours.height), (w, h));

        let mut total = 0i64;
        let mut worst = 0i32;
        for (a, b) in ours
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .zip(theirs.as_chunks::<4>().0)
        {
            for c in 0..3 {
                let d = (a[c] as i32 - b[c] as i32).abs();
                worst = worst.max(d);
                total += d as i64;
            }
        }
        let mean = total as f64 / (w as f64 * h as f64 * 3.0);
        assert!(
            worst <= max_diff,
            "最大誤差 {worst} が許容 {max_diff} を超過 (mean={mean:.2})"
        );
        assert!(
            mean <= mean_limit,
            "平均誤差 {mean:.2} が許容 {mean_limit} を超過"
        );
    }

    fn gradient_rgb(w: u32, h: u32) -> Vec<u8> {
        let mut v = Vec::new();
        for y in 0..h {
            for x in 0..w {
                v.extend_from_slice(&[
                    (x * 255 / w.max(1)) as u8,
                    (y * 255 / h.max(1)) as u8,
                    ((x + y) % 256) as u8,
                ]);
            }
        }
        v
    }

    #[test]
    fn decode_gradient_high_quality() {
        let (w, h) = (128u32, 96u32);
        roundtrip(w, h, &gradient_rgb(w, h), 95, 8, 2.0);
    }

    #[test]
    fn decode_gradient_mid_quality() {
        let (w, h) = (160u32, 120u32);
        roundtrip(w, h, &gradient_rgb(w, h), 70, 12, 3.0);
    }

    #[test]
    fn decode_flat_color() {
        let (w, h) = (64u32, 64u32);
        let rgb = vec![180u8; (w * h * 3) as usize];
        roundtrip(w, h, &rgb, 85, 6, 1.0);
    }

    #[test]
    fn decode_odd_size() {
        // MCU 境界に合わないサイズ（パディング処理の検証）
        let (w, h) = (33u32, 17u32);
        roundtrip(w, h, &gradient_rgb(w, h), 90, 10, 2.5);
    }

    #[test]
    fn decode_photo_like() {
        // 疑似写真: 低周波 + 少しの高周波
        let (w, h) = (200u32, 150u32);
        let mut rgb = Vec::new();
        for y in 0..h {
            for x in 0..w {
                let fx = x as f32 / w as f32 * std::f32::consts::TAU;
                let fy = y as f32 / h as f32 * std::f32::consts::TAU;
                rgb.extend_from_slice(&[
                    ((fx.sin() * 0.4 + 0.5) * 255.0) as u8,
                    ((fy.cos() * 0.4 + 0.5) * 255.0) as u8,
                    (((fx + fy).sin() * 0.3 + 0.5) * 255.0) as u8,
                ]);
            }
        }
        roundtrip(w, h, &rgb, 80, 12, 3.0);
    }

    #[test]
    fn rejects_garbage() {
        assert!(decode(b"not a jpeg").is_err());
        assert!(decode(&[0xFF, 0xD8, 0xFF, 0xD9]).is_err());
    }

    // --- 外部入力の堅牢化（R1）: 細工したセグメントで panic / 過大確保しないこと ---

    fn small_jpeg() -> Vec<u8> {
        let (w, h) = (16u32, 16u32);
        let mut jpg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpg, 85)
            .encode(&gradient_rgb(w, h), w, h, image::ExtendedColorType::Rgb8)
            .unwrap();
        jpg
    }

    /// マーカー `m` のセグメント先頭（FF の位置）を返す。
    fn marker_pos(jpg: &[u8], m: u8) -> usize {
        let mut pos = 2;
        loop {
            assert_eq!(jpg[pos], 0xFF);
            if jpg[pos + 1] == m {
                return pos;
            }
            pos += 2 + u16::from_be_bytes([jpg[pos + 2], jpg[pos + 3]]) as usize;
        }
    }

    #[test]
    fn truncated_segment_bodies_are_errors_not_panics() {
        let cases: [&[u8]; 5] = [
            // 空の SOF / DRI / SOS（本体が 0 バイト）
            &[0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x02],
            &[0xFF, 0xD8, 0xFF, 0xDD, 0x00, 0x02],
            &[0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02],
            // 本体が 3 バイトしかない DQT（8bit 精度なら 65 バイト要る）
            &[0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x05, 0x00, 0x01, 0x02],
            // コンポーネント数 3 を名乗るが成分記述が無い SOF
            &[
                0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x08, 0x08, 0x00, 0x10, 0x00, 0x10, 0x03,
            ],
        ];
        for (i, c) in cases.iter().enumerate() {
            assert!(decode(c).is_err(), "case {i} が Err にならない");
        }
    }

    #[test]
    fn sof_quant_table_selector_out_of_range_is_error() {
        let mut jpg = small_jpeg();
        let sof = marker_pos(&jpg, 0xC0);
        jpg[sof + 4 + 6 + 2] = 7; // 成分 0 の tq
        assert!(decode(&jpg).is_err());
    }

    #[test]
    fn sos_huffman_table_selector_out_of_range_is_error() {
        let mut jpg = small_jpeg();
        let sos = marker_pos(&jpg, 0xDA);
        jpg[sos + 4 + 1 + 1] = 0x77; // 成分 0 の td/ta
        assert!(decode(&jpg).is_err());
    }

    #[test]
    fn sof_zero_sampling_factor_is_error() {
        for comp in 0..3 {
            let mut jpg = small_jpeg();
            let sof = marker_pos(&jpg, 0xC0);
            jpg[sof + 4 + 6 + comp * 3 + 1] = 0x00; // h = v = 0
            assert!(
                decode(&jpg).is_err(),
                "成分 {comp} の h=v=0 が Err にならない"
            );
        }
    }

    #[test]
    fn declared_huge_dimensions_do_not_allocate_gigabytes() {
        let mut jpg = small_jpeg();
        let sof = marker_pos(&jpg, 0xC0);
        jpg[sof + 5..sof + 9].copy_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF]); // 65535 x 65535
        let r = crate::test_support::with_alloc_limit(64 << 20, || decode(&jpg));
        assert!(r.is_err());
    }
    // --- 破壊 fuzz（R1）: panic しない / 1 回の確保が上限を超えない ---

    fn jpeg_bytes(w: u32, h: u32, color: image::ExtendedColorType, quality: u8) -> Vec<u8> {
        let px = match color {
            image::ExtendedColorType::L8 => (0..w * h).map(|i| (i * 7 % 256) as u8).collect(),
            _ => gradient_rgb(w, h),
        };
        let mut jpg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpg, quality)
            .encode(&px, w, h, color)
            .unwrap();
        jpg
    }

    #[test]
    fn fuzz_corrupted_jpeg_never_panics_or_overallocates() {
        for (i, base) in [
            jpeg_bytes(33, 17, image::ExtendedColorType::Rgb8, 80),
            jpeg_bytes(16, 16, image::ExtendedColorType::L8, 60),
        ]
        .iter()
        .enumerate()
        {
            assert!(decode(base).is_ok(), "基準入力がデコードできる");
            crate::test_support::fuzz("jpeg", 0x1111 + i as u64, 2500, base, |d| {
                if let Ok(img) = decode(d) {
                    assert_eq!(img.rgba.len(), img.width as usize * img.height as usize * 4);
                }
            });
        }
    }
    /// 全ブロックが「DC 差分 0・AC は EOB」だけの 16x16 JPEG（成分ごとの標本化比を指定できる）。
    /// DC / AC のハフマン表は「長さ 1 の符号 '0' が 1 つ」だけなので、スキャンはゼロ詰めでよい。
    fn flat_jpeg(hv: [u8; 3]) -> Vec<u8> {
        let mut j = vec![0xFF, 0xD8];
        j.extend_from_slice(&[0xFF, 0xDB, 0x00, 67, 0x00]);
        j.extend(std::iter::repeat_n(1u8, 64));
        j.extend_from_slice(&[0xFF, 0xC0, 0x00, 17, 8, 0, 16, 0, 16, 3]);
        for (i, v) in hv.iter().enumerate() {
            j.extend_from_slice(&[i as u8 + 1, *v, 0]);
        }
        for class_id in [0x00u8, 0x10] {
            j.extend_from_slice(&[0xFF, 0xC4, 0x00, 20, class_id, 1]);
            j.extend_from_slice(&[0u8; 15]);
            j.push(0x00);
        }
        j.extend_from_slice(&[0xFF, 0xDA, 0x00, 12, 3, 1, 0x00, 2, 0x00, 3, 0x00, 0, 63, 0]);
        j.extend(std::iter::repeat_n(0u8, 16));
        j.extend_from_slice(&[0xFF, 0xD9]);
        j
    }

    #[test]
    fn luma_sampled_coarser_than_chroma_is_decoded_within_bounds() {
        // 通常の 4:2:0（輝度が最大標本化）。
        let normal = decode(&flat_jpeg([0x22, 0x11, 0x11])).unwrap();
        assert_eq!((normal.width, normal.height), (16, 16));
        // 輝度 1x1、クロマ 2x2（仕様上は合法）。輝度プレーンを px / py で直接引くと範囲外になる。
        let odd = decode(&flat_jpeg([0x11, 0x22, 0x22])).unwrap();
        assert_eq!(odd.rgba.len(), 16 * 16 * 4);
    }

    #[test]
    fn overallocated_dht_is_error_not_panic() {
        // 278-byte payload: SOI + DHT declaring 255 1-bit codes + 255 symbol values.
        let mut payload = vec![0xFF, 0xD8, 0xFF, 0xC4, 0x01, 0x12, 0x00, 0xFF];
        payload.extend_from_slice(&[0u8; 15]);
        payload.extend_from_slice(&[0u8; 255]);
        assert_eq!(payload.len(), 278);
        assert!(decode(&payload).is_err());
    }

    // --- AVX2 経路とスカラー経路の完全一致（ビット単位） ---

    fn lcg(seed: &mut u64) -> u32 {
        *seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (*seed >> 33) as u32
    }

    #[test]
    fn dc_only_pixel_matches_full_scalar_idct() {
        for dc in (-2048..=2047).step_by(7) {
            let mut block = [0f32; 64];
            block[0] = dc as f32 * 3.0;
            let mut out = [0u8; 64];
            idct_block(&block, &mut out, false);
            assert!(out.iter().all(|&p| p == dc_only_pixel(block[0])), "dc={dc}");
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx2_idct_matches_scalar_on_random_sparse_blocks() {
        if !is_x86_feature_detected!("avx2") {
            return;
        }
        let mut seed = 1u64;
        for case in 0..20_000 {
            let mut natural = [0f32; 64];
            let nnz = [1usize, 2, 3, 8, 64][case % 5];
            for _ in 0..nnz {
                let k = (lcg(&mut seed) % 64) as usize;
                let v = (lcg(&mut seed) % 2048) as i32 - 1024;
                let q = 1 + (lcg(&mut seed) % 64) as i32;
                natural[ZIGZAG[k]] = v as f32 * q as f32;
            }
            let mut transposed = [0f32; 64];
            for (k, &v) in natural.iter().enumerate() {
                transposed[(k % 8) * 8 + k / 8] = v;
            }
            let mut slow = [0u8; 64];
            let mut fast = [0u8; 64];
            idct_block(&natural, &mut slow, false);
            idct_block(&transposed, &mut fast, true);
            assert_eq!(fast, slow, "case={case}");
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn avx2_color_conversion_matches_scalar_for_444_and_420_rows() {
        if !is_x86_feature_detected!("avx2") {
            return;
        }
        let mut seed = 2u64;
        for width in 1..=67usize {
            let y: Vec<u8> = (0..width).map(|_| lcg(&mut seed) as u8).collect();
            let cb: Vec<u8> = (0..width + 8).map(|_| lcg(&mut seed) as u8).collect();
            let cr: Vec<u8> = (0..width + 8).map(|_| lcg(&mut seed) as u8).collect();
            for half in [false, true] {
                let mut slow = vec![[0u8; 4]; width];
                let mut fast = vec![[0u8; 4]; width];
                convert_row(&y, &cb, &cr, &mut slow, half, false);
                convert_row(&y, &cb, &cr, &mut fast, half, true);
                assert_eq!(fast, slow, "width={width} half={half}");
            }
        }
    }

    #[test]
    fn simd_and_scalar_decoders_produce_identical_rgba() {
        let mut cases: Vec<Vec<u8>> = Vec::new();
        for (w, h) in [
            (1u32, 1u32),
            (7, 9),
            (17, 13),
            (33, 17),
            (64, 64),
            (200, 150),
        ] {
            for quality in [40u8, 92, 100] {
                let rgb: Vec<u8> = gradient_rgb(w, h)
                    .iter()
                    .enumerate()
                    .map(|(i, &v)| v ^ ((i * 37 % 23) as u8))
                    .collect();
                let mut jpg = Vec::new();
                JpegEncoder::new_with_quality(&mut jpg, quality)
                    .encode(&rgb, w, h, image::ExtendedColorType::Rgb8)
                    .unwrap();
                cases.push(jpg);
                cases.push(jpeg_bytes(w, h, image::ExtendedColorType::L8, quality));
            }
        }
        for hv in [[0x22, 0x11, 0x11], [0x11, 0x11, 0x11], [0x21, 0x11, 0x11]] {
            cases.push(flat_jpeg(hv));
        }
        for (i, jpg) in cases.iter().enumerate() {
            let mut fast = Vec::new();
            let mut slow = Vec::new();
            let a = decode_into_impl(jpg, &mut fast, true, Parallel::OFF).unwrap();
            let b = decode_into_impl(jpg, &mut slow, false, Parallel::OFF).unwrap();
            assert_eq!(a, b, "case={i}");
            assert!(fast == slow, "case={i}: RGBA が一致しない");
        }
    }
    // --- リスタート区間の並列デコード ---

    const PAR4: Parallel = Parallel {
        min_pixels: 0,
        threads: 4,
    };

    fn synth(
        width: u32,
        height: u32,
        luma_sampling: (u8, u8),
        restart_interval: u16,
        gray: bool,
    ) -> Vec<u8> {
        synth_jpeg::synth_jpeg(&synth_jpeg::SynthSpec {
            width,
            height,
            luma_sampling,
            restart_interval,
            seed: 7 + width as u64 * 31 + height as u64,
            ac_per_block: 5,
            gray,
        })
    }

    /// 逐次と並列の結果（成功ならピクセル、失敗ならメッセージ）。
    fn outcome(jpg: &[u8], par: Parallel) -> std::result::Result<(u32, u32, Vec<u8>), String> {
        let mut rgba = Vec::new();
        decode_into_impl(jpg, &mut rgba, true, par)
            .map(|(w, h)| (w, h, rgba))
            .map_err(|e| format!("{e:#}"))
    }

    #[test]
    fn parallel_restart_decode_matches_sequential_bit_for_bit() {
        let mut checked = 0;
        for sampling in [(1u8, 1u8), (2, 2), (2, 1), (1, 2)] {
            for gray in [false, true] {
                for (w, h) in [(8u32, 8u32), (40, 24), (129, 67), (300, 200)] {
                    let mcus_x = (w as usize).div_ceil(8 * sampling.0 as usize);
                    for ri in [1usize, 2, 3, 7, mcus_x, mcus_x + 1, 1000] {
                        let jpg = synth(w, h, sampling, ri as u16, gray);
                        let seq = outcome(&jpg, Parallel::OFF).expect("sequential decode");
                        assert_eq!(
                            outcome(&jpg, PAR4).as_ref(),
                            Ok(&seq),
                            "{sampling:?} gray={gray} {w}x{h} ri={ri}"
                        );
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 200);
    }

    #[test]
    fn restart_markers_split_into_one_segment_per_interval() {
        let jpg = synth(129, 67, (1, 1), 5, false);
        let sos = marker_pos(&jpg, 0xDA);
        let scan_start = sos + 2 + u16::from_be_bytes([jpg[sos + 2], jpg[sos + 3]]) as usize;
        let total_mcus = 17usize * 9;
        let segs = scan_restart_segments(&jpg, scan_start, total_mcus.div_ceil(5)).unwrap();
        assert_eq!(segs.len(), 31);
        assert_eq!(segs[0].0, scan_start);
        assert_eq!(segs.last().unwrap().1, jpg.len());
        for pair in segs.windows(2) {
            assert_eq!(
                pair[1].0,
                pair[0].1 + 2,
                "区間は RST の 2 バイトだけ空けて連なる"
            );
        }
        // 期待より RST が少ない / 多い解釈は拒否する。
        assert!(scan_restart_segments(&jpg, scan_start, 100).is_none());
        assert_eq!(scan_restart_segments(&jpg, scan_start, 1).unwrap().len(), 1);
    }

    /// 壊れた入力では並列も逐次と同じ結果（同じエラー）になり、panic しない。
    fn assert_same_outcome(jpg: &[u8], what: &str) {
        assert_eq!(
            outcome(jpg, PAR4),
            outcome(jpg, Parallel::OFF),
            "逐次と並列で結果が違う: {what}"
        );
    }

    #[test]
    fn missing_or_foreign_restart_markers_fail_like_the_sequential_decoder() {
        let jpg = synth(160, 96, (1, 1), 5, false);
        let sos = marker_pos(&jpg, 0xDA);
        let scan_start = sos + 2 + u16::from_be_bytes([jpg[sos + 2], jpg[sos + 3]]) as usize;
        let rsts: Vec<usize> = (scan_start..jpg.len() - 1)
            .filter(|&i| jpg[i] == 0xFF && (0xD0..=0xD7).contains(&jpg[i + 1]))
            .collect();
        assert!(rsts.len() > 10);

        // RST を 1 つ欠落させる（以降の区間がずれる）。
        for &at in &[rsts[0], rsts[rsts.len() / 2], *rsts.last().unwrap()] {
            let mut broken = jpg.clone();
            broken.drain(at..at + 2);
            assert_same_outcome(&broken, "RST 欠落");
        }
        // RST を別マーカー (APP0 / EOI / FF 詰め) に置き換える。
        for replacement in [0xE0u8, 0xD9, 0xFF, 0xC4] {
            let mut broken = jpg.clone();
            broken[rsts[3] + 1] = replacement;
            assert_same_outcome(&broken, "RST を別マーカーに置換");
        }
        // 区間が RST の個数より大きい / 小さい DRI。
        let dri = marker_pos(&jpg, 0xDD);
        for interval in [1u16, 4, 6, 40, 0xFFFF] {
            let mut broken = jpg.clone();
            broken[dri + 4..dri + 6].copy_from_slice(&interval.to_be_bytes());
            assert_same_outcome(&broken, "DRI 値の食い違い");
        }
    }

    #[test]
    fn truncated_restart_streams_fail_like_the_sequential_decoder() {
        for sampling in [(1u8, 1u8), (2, 2)] {
            let jpg = synth(96, 64, sampling, 3, false);
            let sos = marker_pos(&jpg, 0xDA);
            let scan_start = sos + 2 + u16::from_be_bytes([jpg[sos + 2], jpg[sos + 3]]) as usize;
            for len in (scan_start..jpg.len()).step_by(7) {
                assert_same_outcome(&jpg[..len], &format!("{sampling:?} 切り詰め {len}"));
            }
        }
    }

    #[test]
    fn corrupted_restart_streams_never_panic_and_match_sequential() {
        let jpg = synth(112, 80, (2, 2), 4, false);
        let sos = marker_pos(&jpg, 0xDA);
        let scan_start = sos + 2 + u16::from_be_bytes([jpg[sos + 2], jpg[sos + 3]]) as usize;
        let mut seed = 99u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        for round in 0..300 {
            let mut broken = jpg.clone();
            for _ in 0..1 + next() % 4 {
                let at = scan_start + next() % (broken.len() - scan_start);
                broken[at] = next() as u8;
            }
            assert_same_outcome(&broken, &format!("ランダム破損 {round}"));
        }
    }

    #[test]
    fn restart_interval_covering_the_whole_image_stays_sequential() {
        let jpg = synth(64, 64, (1, 1), 4096, false);
        assert_eq!(
            outcome(&jpg, PAR4).unwrap(),
            outcome(&jpg, Parallel::OFF).unwrap()
        );
    }

    #[test]
    fn multiple_corrupted_segments_always_report_the_earliest_error() {
        // 64 区間（各 12 MCU）を作り、先頭ジョブ末尾 (s=3) と後続ジョブ先頭群 (s=4..64) に
        // 別種のエラーを仕込む。後続スレッドが先に失敗しても s=3 のエラーを落とさないこと。
        let jpg = synth(256, 192, (1, 1), 12, false);
        let sos = marker_pos(&jpg, 0xDA);
        let scan_start = sos + 2 + u16::from_be_bytes([jpg[sos + 2], jpg[sos + 3]]) as usize;
        let segs = scan_restart_segments(&jpg, scan_start, 64).unwrap();
        assert_eq!(segs.len(), 64);

        // synth_jpeg のハフマン表に対する 2 種類の即発エラー（0xFF を含まないバイト列）:
        // - invalid_dc: 4bit 未定義 DC 符号 (1111)
        // - ac_overflow: DC=0 (0000) + ZRL×3 (k=49) + run=15/size=1 (k=64 で範囲外)
        let invalid_dc: &[u8] = &[0xF0, 0x00];
        let ac_overflow: &[u8] = &[0x00, 0x10, 0x10, 0x19, 0x80];

        let patch = |base: &[u8], targets: &[(usize, &[u8])]| {
            let mut buf = base.to_vec();
            for &(seg_idx, payload) in targets {
                let (start, end) = segs[seg_idx];
                assert!(end - start >= payload.len());
                buf[start..start + payload.len()].copy_from_slice(payload);
            }
            buf
        };

        let only_ac = patch(&jpg, &[(3, ac_overflow)]);
        let only_dc = patch(&jpg, &[(4, invalid_dc)]);
        let err_ac = outcome(&only_ac, Parallel::OFF).unwrap_err();
        let err_dc = outcome(&only_dc, Parallel::OFF).unwrap_err();
        assert_ne!(err_ac, err_dc, "2 つの破損種別は別エラーになる前提");

        let par8 = Parallel {
            min_pixels: 0,
            threads: 8,
        };
        for (low_payload, high_payload, expected) in [
            (ac_overflow, invalid_dc, &err_ac),
            (invalid_dc, ac_overflow, &err_dc),
        ] {
            let mut targets = vec![(3usize, low_payload)];
            for s in 4..segs.len() {
                targets.push((s, high_payload));
            }
            let both = patch(&jpg, &targets);
            assert_eq!(outcome(&both, Parallel::OFF).as_ref(), Err(expected));
            for round in 0..40 {
                assert_eq!(
                    outcome(&both, PAR4).as_ref(),
                    Err(expected),
                    "PAR4 round={round}"
                );
                assert_eq!(
                    outcome(&both, par8).as_ref(),
                    Err(expected),
                    "PAR8 round={round}"
                );
            }
        }
    }

    mod synth_jpeg {
        pub struct SynthSpec {
            pub width: u32,
            pub height: u32,
            pub luma_sampling: (u8, u8),
            pub restart_interval: u16,
            pub seed: u64,
            pub ac_per_block: u32,
            pub gray: bool,
        }

        struct Lcg(u64);

        impl Lcg {
            fn next(&mut self) -> u32 {
                self.0 = self
                    .0
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (self.0 >> 33) as u32
            }
        }

        struct BitWriter {
            out: Vec<u8>,
            acc: u32,
            nbits: u32,
        }

        impl BitWriter {
            fn put(&mut self, value: u32, n: u32) {
                if n == 0 {
                    return;
                }
                self.acc = (self.acc << n) | (value & ((1u32 << n) - 1));
                self.nbits += n;
                while self.nbits >= 8 {
                    let b = (self.acc >> (self.nbits - 8)) as u8;
                    self.out.push(b);
                    if b == 0xFF {
                        self.out.push(0x00);
                    }
                    self.nbits -= 8;
                }
            }

            fn flush_with_ones(&mut self) {
                if self.nbits > 0 {
                    let pad = 8 - self.nbits;
                    self.put((1 << pad) - 1, pad);
                }
                self.acc = 0;
                self.nbits = 0;
            }
        }

        fn category(v: i32) -> u32 {
            32 - v.unsigned_abs().leading_zeros()
        }

        fn amplitude_bits(v: i32, n: u32) -> u32 {
            if v >= 0 {
                v as u32
            } else {
                (v - 1) as u32 & ((1 << n) - 1)
            }
        }

        fn segment(out: &mut Vec<u8>, marker: u8, body: &[u8]) {
            out.extend_from_slice(&[0xFF, marker]);
            out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(body);
        }

        pub fn synth_jpeg(spec: &SynthSpec) -> Vec<u8> {
            let (lh, lv) = (spec.luma_sampling.0 as usize, spec.luma_sampling.1 as usize);
            let ncomp = if spec.gray { 1 } else { 3 };
            let (hmax, vmax) = (lh, lv);
            let mcus_x = (spec.width as usize).div_ceil(hmax * 8);
            let mcus_y = (spec.height as usize).div_ceil(vmax * 8);

            let mut out = vec![0xFF, 0xD8];
            let mut dqt = vec![0u8];
            dqt.extend((0..64).map(|i| 2 + (i / 8) as u8));
            segment(&mut out, 0xDB, &dqt);

            let mut sof = vec![8u8];
            sof.extend_from_slice(&(spec.height as u16).to_be_bytes());
            sof.extend_from_slice(&(spec.width as u16).to_be_bytes());
            sof.push(ncomp as u8);
            for c in 0..ncomp {
                let (h, v) = if c == 0 { (lh as u8, lv as u8) } else { (1, 1) };
                sof.extend_from_slice(&[c as u8 + 1, (h << 4) | v, 0]);
            }
            segment(&mut out, 0xC0, &sof);

            let mut dht = vec![0x00u8];
            let mut counts = [0u8; 16];
            counts[3] = 12;
            dht.extend_from_slice(&counts);
            dht.extend(0..12u8);
            let ac_symbols: Vec<u8> = [0x00u8, 0xF0]
                .into_iter()
                .chain((0..16u8).flat_map(|r| (1..=10u8).map(move |s| (r << 4) | s)))
                .collect();
            dht.push(0x10);
            let mut counts = [0u8; 16];
            counts[7] = ac_symbols.len() as u8;
            dht.extend_from_slice(&counts);
            dht.extend_from_slice(&ac_symbols);
            segment(&mut out, 0xC4, &dht);
            let ac_code = |sym: u8| ac_symbols.iter().position(|&s| s == sym).unwrap() as u32;

            if spec.restart_interval > 0 {
                segment(&mut out, 0xDD, &spec.restart_interval.to_be_bytes());
            }

            let mut sos = vec![ncomp as u8];
            for c in 0..ncomp {
                sos.extend_from_slice(&[c as u8 + 1, 0x00]);
            }
            sos.extend_from_slice(&[0, 63, 0]);
            segment(&mut out, 0xDA, &sos);

            let mut rng = Lcg(spec.seed);
            let mut bw = BitWriter {
                out,
                acc: 0,
                nbits: 0,
            };
            let mut pred = [0i32; 3];
            let mut rst = 0u8;
            for mcu_count in 0..mcus_x * mcus_y {
                if spec.restart_interval > 0
                    && mcu_count > 0
                    && mcu_count.is_multiple_of(spec.restart_interval as usize)
                {
                    bw.flush_with_ones();
                    bw.out.extend_from_slice(&[0xFF, 0xD0 + (rst & 7)]);
                    rst = rst.wrapping_add(1);
                    pred = [0; 3];
                }
                for (c, dc_pred) in pred.iter_mut().enumerate().take(ncomp) {
                    let blocks = if c == 0 { lh * lv } else { 1 };
                    for _ in 0..blocks {
                        let diff = (rng.next() % 61) as i32 - 30 - *dc_pred / 16;
                        let cat = category(diff);
                        bw.put(cat, 4);
                        bw.put(amplitude_bits(diff, cat), cat);
                        *dc_pred += diff;

                        let mut k = 1usize;
                        let n_ac = spec.ac_per_block / 2 + rng.next() % (spec.ac_per_block + 1);
                        for _ in 0..n_ac {
                            let run = (rng.next() % 4) as usize;
                            if k + run >= 64 {
                                break;
                            }
                            let size = 1 + rng.next() % 4;
                            let mag = 1 + (rng.next() % ((1 << size) - 1)) as i32;
                            let mag = mag.max(1 << (size - 1));
                            let v = if rng.next() & 1 == 0 { mag } else { -mag };
                            bw.put(ac_code(((run as u8) << 4) | size as u8), 8);
                            bw.put(amplitude_bits(v, size), size);
                            k += run + 1;
                        }
                        if k < 64 {
                            bw.put(ac_code(0x00), 8);
                        }
                    }
                }
            }
            bw.flush_with_ones();
            bw.out.extend_from_slice(&[0xFF, 0xD9]);
            bw.out
        }
    }
}

//! JPEG デコーダ（自作）。ベースライン DCT (SOF0)・ハフマン符号のみ対応。
//! プログレッシブ (SOF2) や算術符号は非対応。出力は straight RGBA8。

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
#[allow(clippy::too_many_arguments)]
fn idct_1d(x0: f32, x1: f32, x2: f32, x3: f32, x4: f32, x5: f32, x6: f32, x7: f32) -> [f32; 8] {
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
        let r = idct_1d(
            block[b],
            block[b + 1],
            block[b + 2],
            block[b + 3],
            block[b + 4],
            block[b + 5],
            block[b + 6],
            block[b + 7],
        );
        tmp[b..b + 8].copy_from_slice(&r);
    }
    for x in 0..8 {
        let c = idct_1d(
            tmp[x],
            tmp[8 + x],
            tmp[16 + x],
            tmp[24 + x],
            tmp[32 + x],
            tmp[40 + x],
            tmp[48 + x],
            tmp[56 + x],
        );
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
    decode_into_impl(data, rgba, true)
}

/// `allow_simd` が false ならスカラー経路だけを使う（SIMD 経路との差分テスト用）。
fn decode_into_impl(data: &[u8], rgba: &mut Vec<u8>, allow_simd: bool) -> Result<(u32, u32)> {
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
                return decode_scan(
                    data,
                    seg_end,
                    width,
                    height,
                    &comps,
                    &qt,
                    &dc_tables,
                    &ac_tables,
                    restart_interval,
                    rgba,
                    simd_enabled(allow_simd),
                );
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

#[allow(clippy::too_many_arguments)]
fn decode_scan(
    data: &[u8],
    scan_start: usize,
    width: usize,
    height: usize,
    comps_in: &[Component],
    qt: &[[u16; 64]; 4],
    dc_tables: &[Option<Huffman>],
    ac_tables: &[Option<Huffman>],
    restart_interval: usize,
    rgba: &mut Vec<u8>,
    simd: bool,
) -> Result<(u32, u32)> {
    ensure!(width > 0 && height > 0, "画像サイズが不正");
    ensure!(
        width * height <= MAX_PIXELS,
        "画像が大きすぎます: {width}x{height}"
    );
    let mut comps: Vec<Component> = comps_in.to_vec();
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

    // コンポーネントごとのプレーン（MCU グリッドに切り上げたサイズ）
    let mut planes: Vec<Vec<u8>> = comps
        .iter()
        .map(|c| vec![0u8; (mcus_x * c.h * 8) * (mcus_y * c.v * 8)])
        .collect();

    let mut br = BitReader::new(data, scan_start);
    let mut block = [0f32; 64];
    let mut pixels = [0u8; 64];
    let mut mcu_count = 0usize;
    #[cfg(target_arch = "x86_64")]
    let zigzag = if simd { &ZIGZAG_T } else { &ZIGZAG };
    #[cfg(not(target_arch = "x86_64"))]
    let zigzag = &ZIGZAG;

    for my in 0..mcus_y {
        for mx in 0..mcus_x {
            if restart_interval > 0 && mcu_count > 0 && mcu_count.is_multiple_of(restart_interval) {
                br.sync_restart()?;
                for c in comps.iter_mut() {
                    c.dc_pred = 0;
                }
            }
            mcu_count += 1;

            for (ci, comp) in comps.iter_mut().enumerate() {
                let dc = dc_tables[comp.td]
                    .as_ref()
                    .context("DC ハフマン表がありません")?;
                let ac = ac_tables[comp.ta]
                    .as_ref()
                    .context("AC ハフマン表がありません")?;
                let q = &qt[comp.tq];
                let plane_w = mcus_x * comp.h * 8;

                for by in 0..comp.v {
                    for bx in 0..comp.h {
                        // --- 1 ブロックのデコード ---
                        block.fill(0.0);
                        // DC
                        let t = dc.decode(&mut br)? as u32;
                        ensure!(t <= 11, "DC カテゴリが不正");
                        let diff = extend(br.get_bits(t)?, t);
                        comp.dc_pred = comp.dc_pred.wrapping_add(diff);
                        block[0] = comp.dc_pred as f32 * q[0] as f32;
                        // AC
                        let mut has_ac = false;
                        let mut k = 1usize;
                        while k < 64 {
                            let rs = ac.decode(&mut br)?;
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
                            idct_block(&block, &mut pixels, simd);
                        } else {
                            pixels.fill(dc_only_pixel(block[0]));
                        }
                        let ox = (mx * comp.h + bx) * 8;
                        let oy = (my * comp.v + by) * 8;
                        for (y, src) in pixels.as_chunks::<8>().0.iter().enumerate() {
                            let row = (oy + y) * plane_w + ox;
                            planes[ci][row..row + 8].copy_from_slice(src);
                        }
                    }
                }
            }
        }
    }

    // YCbCr → RGBA（クロマは最近傍アップサンプル）
    rgba.clear();
    rgba.resize(width * height * 4, 255);
    let dst_pixels = rgba.as_chunks_mut::<4>().0;
    if comps.len() == 1 {
        let plane_w = mcus_x * comps[0].h * 8;
        let plane = &planes[0];
        for y in 0..height {
            let src_row = &plane[y * plane_w..y * plane_w + width];
            let dst_row = &mut dst_pixels[y * width..(y + 1) * width];
            for (dst, &g) in dst_row.iter_mut().zip(src_row) {
                *dst = [g, g, g, 255];
            }
        }
    } else {
        let yw = mcus_x * comps[0].h * 8;
        let cbw = mcus_x * comps[1].h * 8;
        let crw = mcus_x * comps[2].h * 8;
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
        if is_444 {
            for py in 0..height {
                let y_row = &p_y[py * yw..py * yw + width];
                let cb_row = &p_cb[py * cbw..py * cbw + width];
                let cr_row = &p_cr[py * crw..py * crw + width];
                let dst_row = &mut dst_pixels[py * width..(py + 1) * width];
                convert_row(y_row, cb_row, cr_row, dst_row, false, simd);
            }
        } else if is_420 {
            for py in 0..height {
                let y_row = &p_y[py * yw..py * yw + width];
                let cy = py >> 1;
                let cb_row = &p_cb[cy * cbw..];
                let cr_row = &p_cr[cy * crw..];
                let dst_row = &mut dst_pixels[py * width..(py + 1) * width];
                convert_row(y_row, cb_row, cr_row, dst_row, true, simd);
            }
        } else {
            for py in 0..height {
                let ly = py * comps[0].v / vmax;
                let cy = py * comps[1].v / vmax;
                let cy2 = py * comps[2].v / vmax;
                let y_row = &p_y[ly * yw..];
                let cb_row = &p_cb[cy * cbw..];
                let cr_row = &p_cr[cy2 * crw..];
                let dst_row = &mut dst_pixels[py * width..(py + 1) * width];
                for (px, dst) in dst_row.iter_mut().enumerate() {
                    let lx = px * comps[0].h / hmax;
                    let cx = px * comps[1].h / hmax;
                    let cx2 = px * comps[2].h / hmax;
                    *dst = ycbcr_to_rgba(y_row[lx], cb_row[cx], cr_row[cx2]);
                }
            }
        }
    }

    Ok((width as u32, height as u32))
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
            let a = decode_into_impl(jpg, &mut fast, true).unwrap();
            let b = decode_into_impl(jpg, &mut slow, false).unwrap();
            assert_eq!(a, b, "case={i}");
            assert!(fast == slow, "case={i}: RGBA が一致しない");
        }
    }
}

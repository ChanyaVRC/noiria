//! ベースライン JPEG (SOF0) の無劣化最適化（純 Rust・依存なし）。
//!
//! `image::codecs::jpeg::JpegEncoder` が出力したベースライン JPEG から量子化済み DCT 係数だけを
//! 無劣化で取り出し、以下の 2 つを適用して再符号化する:
//! 1. **2-pass 最適ハフマン符号**（ITU-T T.81 Annex K.2 準拠。全 1 符号を予約しつつ 16bit 以下に制限）
//! 2. **DRI (`0xFFDD`) + `RST0..RST7` リスタートマーカー**（MCU 行境界で 4〜8 ストリップ分割）
//!
//! 量子化テーブルと全 DCT 係数をそのまま保持するため、デコード結果（画素・PSNR）は入力と完全一致する。

use std::cmp::Reverse;
use std::collections::BinaryHeap;

/// 既定の DRI ストリップ分割目標数（1080p なら 8 ストリップ = RST 7 個、オーバーヘッド数十バイト）。
pub const DEFAULT_RESTART_STRIPS: u16 = 8;

/// `noiria_core::codec::jpeg::MAX_PIXELS` と揃えた受け入れ画素数上限（8192×8192）。
const MAX_PIXELS: u64 = 1 << 26;

/// `decode_blocks` で確保する 8×8 ブロック数の上限（8192×8192 4:4:4 相当 + 端数余裕）。
const MAX_BLOCKS: usize = 4 * 1024 * 1024;

/// ベースライン JPEG (SOF0) を 2-pass 最適ハフマン符号 + DRI/RST で無劣化再符号化する。
/// `target_strips <= 1` なら DRI なし。非対応形式や不正入力なら `None`。
pub fn optimize(jpeg: &[u8], target_strips: u16) -> Option<Vec<u8>> {
    let parsed = parse_baseline_jpeg(jpeg)?;
    let blocks = decode_blocks(&parsed)?;

    let mcus_x = parsed.mcus_x;
    let mcus_y = parsed.mcus_y;
    let restart_interval = compute_restart_interval(mcus_x, mcus_y, target_strips);
    let ri = restart_interval as usize;

    // どの DC/AC ハフマン表スロットが実際に参照されるか調べる。
    let mut dc_used = [false; 4];
    let mut ac_used = [false; 4];
    for comp in &parsed.comps {
        dc_used[comp.td] = true;
        ac_used[comp.ta] = true;
    }

    // Pass 1: リスタート境界の DC 予測リセットを含めて正確な記号頻度を集計する。
    let mut dc_freq = [[0u64; 256]; 4];
    let mut ac_freq = [[0u64; 256]; 4];
    let mut dc_pred = [0i32; 4];
    let mut block_idx = 0usize;
    for mcu_idx in 0..(mcus_x * mcus_y) {
        if ri > 0 && mcu_idx > 0 && mcu_idx.is_multiple_of(ri) {
            dc_pred.fill(0);
        }
        for (ci, comp) in parsed.comps.iter().enumerate() {
            for _ in 0..(comp.h * comp.v) {
                let block = &blocks[block_idx];
                block_idx += 1;
                let diff = i32::from(block[0]) - dc_pred[ci];
                dc_pred[ci] = i32::from(block[0]);
                let cat = category(diff);
                if cat > 11 {
                    return None;
                }
                dc_freq[comp.td][cat] += 1;

                let mut zero_run = 0usize;
                for &v in &block[1..] {
                    if v == 0 {
                        zero_run += 1;
                        continue;
                    }
                    while zero_run >= 16 {
                        ac_freq[comp.ta][0xF0] += 1;
                        zero_run -= 16;
                    }
                    let s = category(i32::from(v));
                    if s > 10 {
                        return None;
                    }
                    ac_freq[comp.ta][(zero_run << 4) | s] += 1;
                    zero_run = 0;
                }
                if zero_run > 0 {
                    ac_freq[comp.ta][0x00] += 1;
                }
            }
        }
    }

    let dc_opt: [Option<OptHuffman>; 4] =
        std::array::from_fn(|i| dc_used[i].then(|| build_optimal_huffman(&dc_freq[i])));
    let ac_opt: [Option<OptHuffman>; 4] =
        std::array::from_fn(|i| ac_used[i].then(|| build_optimal_huffman(&ac_freq[i])));

    // Pass 2: ヘッダとエントロピー符号化データを書き出す。
    let mut out = Vec::with_capacity(jpeg.len());
    out.extend_from_slice(&[0xFF, 0xD8]); // SOI
    if let Some(app0) = parsed.app0 {
        write_segment(&mut out, 0xE0, app0);
    }
    for dqt in &parsed.dqts {
        write_segment(&mut out, 0xDB, dqt);
    }
    write_segment(&mut out, 0xC0, parsed.sof0);
    if restart_interval > 0 {
        write_segment(&mut out, 0xDD, &restart_interval.to_be_bytes());
    }
    write_dht_segment(&mut out, &dc_opt, &ac_opt);
    write_segment(&mut out, 0xDA, parsed.sos);

    let mut bw = BitWriter::new(&mut out);
    dc_pred.fill(0);
    let mut block_idx = 0usize;
    let mut rst_idx = 0u8;
    for mcu_idx in 0..(mcus_x * mcus_y) {
        if ri > 0 && mcu_idx > 0 && mcu_idx.is_multiple_of(ri) {
            bw.flush_ones();
            bw.emit_marker(0xD0 + (rst_idx & 7));
            rst_idx = rst_idx.wrapping_add(1);
            dc_pred.fill(0);
        }
        for (ci, comp) in parsed.comps.iter().enumerate() {
            let dc = dc_opt[comp.td].as_ref()?;
            let ac = ac_opt[comp.ta].as_ref()?;
            for _ in 0..(comp.h * comp.v) {
                let block = &blocks[block_idx];
                block_idx += 1;

                let diff = i32::from(block[0]) - dc_pred[ci];
                dc_pred[ci] = i32::from(block[0]);
                let cat = category(diff);
                bw.write_bits(u32::from(dc.code[cat]), dc.len[cat]);
                if cat > 0 {
                    bw.write_bits(encode_amplitude(diff, cat), cat as u8);
                }

                let mut zero_run = 0usize;
                for &v in &block[1..] {
                    if v == 0 {
                        zero_run += 1;
                        continue;
                    }
                    while zero_run >= 16 {
                        bw.write_bits(u32::from(ac.code[0xF0]), ac.len[0xF0]);
                        zero_run -= 16;
                    }
                    let s = category(i32::from(v));
                    let sym = (zero_run << 4) | s;
                    bw.write_bits(u32::from(ac.code[sym]), ac.len[sym]);
                    bw.write_bits(encode_amplitude(i32::from(v), s), s as u8);
                    zero_run = 0;
                }
                if zero_run > 0 {
                    bw.write_bits(u32::from(ac.code[0x00]), ac.len[0x00]);
                }
            }
        }
    }
    bw.flush_ones();
    out.extend_from_slice(&[0xFF, 0xD9]); // EOI
    Some(out)
}

fn compute_restart_interval(mcus_x: usize, mcus_y: usize, target_strips: u16) -> u16 {
    if target_strips < 2 || mcus_y < 2 || mcus_x == 0 {
        return 0;
    }
    let strips = usize::from(target_strips).min(mcus_y);
    let rows_per_strip = mcus_y.div_ceil(strips);
    let max_rows = usize::from(u16::MAX) / mcus_x;
    if max_rows == 0 {
        return 0;
    }
    let rows = rows_per_strip.min(max_rows);
    let ri = rows * mcus_x;
    let total_mcus = mcus_x.checked_mul(mcus_y).unwrap_or(0);
    if ri == 0 || ri >= total_mcus {
        0
    } else {
        ri as u16
    }
}

fn write_segment(out: &mut Vec<u8>, marker: u8, body: &[u8]) {
    out.push(0xFF);
    out.push(marker);
    let len = (body.len() + 2) as u16;
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(body);
}

fn write_dht_segment(
    out: &mut Vec<u8>,
    dc: &[Option<OptHuffman>; 4],
    ac: &[Option<OptHuffman>; 4],
) {
    let mut body = Vec::new();
    for (id, table) in dc.iter().enumerate() {
        if let Some(t) = table {
            body.push(id as u8);
            body.extend_from_slice(&t.counts);
            body.extend_from_slice(&t.values);
        }
    }
    for (id, table) in ac.iter().enumerate() {
        if let Some(t) = table {
            body.push(0x10 | (id as u8));
            body.extend_from_slice(&t.counts);
            body.extend_from_slice(&t.values);
        }
    }
    write_segment(out, 0xC4, &body);
}

#[inline]
fn category(v: i32) -> usize {
    let a = v.unsigned_abs();
    if a == 0 {
        0
    } else {
        (32 - a.leading_zeros()) as usize
    }
}

#[inline]
fn encode_amplitude(v: i32, cat: usize) -> u32 {
    if v >= 0 {
        v as u32
    } else {
        (v + (1 << cat) - 1) as u32
    }
}

#[inline]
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

struct OptHuffman {
    counts: [u8; 16],
    values: Vec<u8>,
    code: [u16; 256],
    len: [u8; 256],
}

/// ITU-T T.81 Annex K.2 に従って 16bit 以下・全 1 符号なしの最適ハフマン表を構築する。
fn build_optimal_huffman(freq: &[u64; 256]) -> OptHuffman {
    let mut used: Vec<(u8, u64)> = freq
        .iter()
        .enumerate()
        .filter(|&(_, &f)| f > 0)
        .map(|(s, &f)| (s as u8, f))
        .collect();
    if used.is_empty() {
        let mut counts = [0u8; 16];
        counts[0] = 1;
        let mut len = [0u8; 256];
        len[0] = 1;
        return OptHuffman {
            counts,
            values: vec![0],
            code: [0u16; 256],
            len,
        };
    }

    // 実記号の重みを 2*freq (>= 2)、ダミー記号 256 の重みを 1 にすることで
    // ダミー記号を必ず最深部に置き、除去後に全 1 符号が決して割り当てられないことを保証する。
    const DUMMY: u16 = 256;
    const FIRST_INTERNAL: u16 = 257;
    let mut heap: BinaryHeap<Reverse<(u64, u16)>> = BinaryHeap::with_capacity(used.len() + 1);
    heap.push(Reverse((1, DUMMY)));
    for &(sym, f) in &used {
        heap.push(Reverse((f.saturating_mul(2), u16::from(sym))));
    }
    let mut internal: Vec<(u16, u16)> = Vec::with_capacity(used.len());
    while heap.len() > 1 {
        let Reverse((w1, n1)) = heap.pop().unwrap();
        let Reverse((w2, n2)) = heap.pop().unwrap();
        let id = FIRST_INTERNAL + internal.len() as u16;
        internal.push((n1, n2));
        heap.push(Reverse((w1.saturating_add(w2), id)));
    }

    let mut bits = [0usize; 260];
    let mut max_depth = 0usize;
    let mut stack = vec![(heap.pop().unwrap().0.1, 0usize)];
    while let Some((node, depth)) = stack.pop() {
        if node < FIRST_INTERNAL {
            bits[depth] += 1;
            max_depth = max_depth.max(depth);
        } else {
            let (l, r) = internal[(node - FIRST_INTERNAL) as usize];
            stack.push((l, depth + 1));
            stack.push((r, depth + 1));
        }
    }

    // ITU-T T.81 Fig. K.3 (Adjust_bits): 16bit 超の葉ペアを浅い葉の分割で押し上げる。
    let mut i = max_depth;
    while i > 16 {
        while bits[i] > 0 {
            let mut j = i - 2;
            while bits[j] == 0 {
                j -= 1;
            }
            bits[i] -= 2;
            bits[i - 1] += 1;
            bits[j + 1] += 2;
            bits[j] -= 1;
        }
        i -= 1;
    }
    // 最長の符号長からダミー記号 1 個を取り除く。
    let mut k = 16usize;
    while bits[k] == 0 {
        k -= 1;
    }
    bits[k] -= 1;

    used.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut counts = [0u8; 16];
    for len in 1..=16 {
        counts[len - 1] = bits[len] as u8;
    }
    let values: Vec<u8> = used.iter().map(|&(s, _)| s).collect();
    let mut code = [0u16; 256];
    let mut len_tbl = [0u8; 256];
    let mut c = 0u32;
    let mut idx = 0usize;
    for l in 1..=16usize {
        for _ in 0..counts[l - 1] {
            let sym = values[idx] as usize;
            debug_assert!(
                c < (1u32 << l) - 1,
                "JPEG では全 1 符号を割り当ててはならない"
            );
            code[sym] = c as u16;
            len_tbl[sym] = l as u8;
            c += 1;
            idx += 1;
        }
        c <<= 1;
    }

    OptHuffman {
        counts,
        values,
        code,
        len: len_tbl,
    }
}

struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    buf: u64,
    nbits: u8,
}

impl<'a> BitWriter<'a> {
    fn new(out: &'a mut Vec<u8>) -> Self {
        Self {
            out,
            buf: 0,
            nbits: 0,
        }
    }

    #[inline]
    fn write_bits(&mut self, bits: u32, n: u8) {
        if n == 0 {
            return;
        }
        let mask = (1u64 << n) - 1;
        self.buf = (self.buf << n) | (u64::from(bits) & mask);
        self.nbits += n;
        while self.nbits >= 8 {
            self.nbits -= 8;
            let b = (self.buf >> self.nbits) as u8;
            self.out.push(b);
            if b == 0xFF {
                self.out.push(0x00);
            }
        }
    }

    /// 端数ビットを 1 で埋めてバイト境界へ揃える（ITU-T T.81）。
    fn flush_ones(&mut self) {
        if self.nbits > 0 {
            let pad = 8 - self.nbits;
            self.write_bits((1u32 << pad) - 1, pad);
        }
    }

    fn emit_marker(&mut self, marker: u8) {
        debug_assert_eq!(self.nbits, 0);
        self.out.push(0xFF);
        self.out.push(marker);
    }
}

// ---------------------------------------------------------------------
// 入力ベースライン JPEG のパーサ + 係数デコーダ
// ---------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Comp {
    id: u8,
    h: usize,
    v: usize,
    td: usize,
    ta: usize,
}

struct DecHuffman {
    fast: [u16; 512],
    mincode: [i32; 17],
    maxcode: [i32; 17],
    valptr: [i32; 17],
    values: Vec<u8>,
}

impl DecHuffman {
    fn new(counts: &[u8; 16], values: Vec<u8>) -> Option<Self> {
        let mut left = 1i32;
        for &c in counts {
            left = (left << 1) - i32::from(c);
            if left < 0 {
                return None;
            }
        }
        let mut fast = [0u16; 512];
        let mut mincode = [0i32; 17];
        let mut maxcode = [-1i32; 17];
        let mut valptr = [0i32; 17];
        let mut code = 0i32;
        let mut k = 0i32;
        for len in 1..=16usize {
            valptr[len] = k;
            mincode[len] = code;
            let cnt = counts[len - 1] as usize;
            if len <= 9 {
                let shift = 9 - len;
                for j in 0..cnt {
                    let val = *values.get(k as usize + j)?;
                    let base = ((code as usize) + j) << shift;
                    let fill = 1usize << shift;
                    let entry = ((len as u16) << 8) | u16::from(val);
                    fast[base..base + fill].fill(entry);
                }
            }
            code += cnt as i32;
            k += cnt as i32;
            maxcode[len] = code - 1;
            code <<= 1;
        }
        Some(Self {
            fast,
            mincode,
            maxcode,
            valptr,
            values,
        })
    }

    #[inline]
    fn decode(&self, br: &mut BitReader<'_>) -> Option<u8> {
        let peek = br.peek16();
        let entry = self.fast[(peek >> 7) as usize];
        let fast_len = u32::from(entry >> 8);
        if fast_len != 0 {
            br.consume(fast_len);
            return Some(entry as u8);
        }
        let peek_i = i32::from(peek);
        for len in 10..=16usize {
            let code = peek_i >> (16 - len);
            if self.maxcode[len] >= 0 && code <= self.maxcode[len] && code >= self.mincode[len] {
                br.consume(len as u32);
                let idx = (self.valptr[len] + code - self.mincode[len]) as usize;
                return self.values.get(idx).copied();
            }
        }
        None
    }
}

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

    fn fill(&mut self) {
        while self.nbits <= 24 {
            if self.pos >= self.data.len() {
                self.bits |= 0xFF << (24 - self.nbits);
                self.nbits += 8;
                continue;
            }
            let b = self.data[self.pos];
            if b == 0xFF {
                let next = self.data.get(self.pos + 1).copied().unwrap_or(0xD9);
                if next == 0x00 {
                    self.pos += 2;
                } else {
                    self.bits |= 0xFF << (24 - self.nbits);
                    self.nbits += 8;
                    continue;
                }
            } else {
                self.pos += 1;
            }
            self.bits |= u32::from(b) << (24 - self.nbits);
            self.nbits += 8;
        }
    }

    #[inline]
    fn peek16(&mut self) -> u16 {
        self.fill();
        (self.bits >> 16) as u16
    }

    #[inline]
    fn consume(&mut self, n: u32) {
        self.bits <<= n;
        self.nbits -= n;
    }

    #[inline]
    fn get_bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        self.fill();
        let v = self.bits >> (32 - n);
        self.consume(n);
        v
    }

    fn sync_restart(&mut self) -> Option<()> {
        self.bits = 0;
        self.nbits = 0;
        while self.pos + 1 < self.data.len() {
            if self.data[self.pos] == 0xFF {
                let m = self.data[self.pos + 1];
                if (0xD0..=0xD7).contains(&m) {
                    self.pos += 2;
                    return Some(());
                }
                if m == 0x00 {
                    self.pos += 2;
                    continue;
                }
                return None;
            }
            self.pos += 1;
        }
        None
    }
}

struct ParsedJpeg<'a> {
    data: &'a [u8],
    app0: Option<&'a [u8]>,
    dqts: Vec<&'a [u8]>,
    sof0: &'a [u8],
    sos: &'a [u8],
    scan_start: usize,
    mcus_x: usize,
    mcus_y: usize,
    in_restart_interval: usize,
    comps: Vec<Comp>,
    dc_tables: [Option<DecHuffman>; 4],
    ac_tables: [Option<DecHuffman>; 4],
}

fn parse_baseline_jpeg(data: &[u8]) -> Option<ParsedJpeg<'_>> {
    if data.len() < 4 || data[0] != 0xFF || data[1] != 0xD8 {
        return None;
    }
    let mut app0 = None;
    let mut dqts = Vec::new();
    let mut sof0 = None;
    let mut comps: Vec<Comp> = Vec::new();
    let mut width = 0usize;
    let mut height = 0usize;
    let mut in_restart_interval = 0usize;
    let mut dc_tables: [Option<DecHuffman>; 4] = [None, None, None, None];
    let mut ac_tables: [Option<DecHuffman>; 4] = [None, None, None, None];

    let mut pos = 2usize;
    while pos + 2 <= data.len() {
        if data[pos] != 0xFF {
            return None;
        }
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        let marker = *data.get(pos)?;
        pos += 1;
        if marker == 0xD9 {
            return None;
        }
        let len = u16::from_be_bytes([*data.get(pos)?, *data.get(pos + 1)?]) as usize;
        if len < 2 || pos + len > data.len() {
            return None;
        }
        let seg = &data[pos + 2..pos + len];
        let seg_end = pos + len;
        match marker {
            0xE0 if app0.is_none() => app0 = Some(seg),
            0xDB => dqts.push(seg),
            0xC4 => {
                let mut p = 0;
                while p + 17 <= seg.len() {
                    let class = seg[p] >> 4;
                    let id = (seg[p] & 15) as usize;
                    if id >= 4 || class > 1 {
                        return None;
                    }
                    let mut counts = [0u8; 16];
                    counts.copy_from_slice(&seg[p + 1..p + 17]);
                    let total: usize = counts.iter().map(|&c| usize::from(c)).sum();
                    if p + 17 + total > seg.len() {
                        return None;
                    }
                    let values = seg[p + 17..p + 17 + total].to_vec();
                    let tbl = DecHuffman::new(&counts, values)?;
                    if class == 0 {
                        dc_tables[id] = Some(tbl);
                    } else {
                        ac_tables[id] = Some(tbl);
                    }
                    p += 17 + total;
                }
            }
            0xC0 => {
                if seg.len() < 6 || seg[0] != 8 {
                    return None;
                }
                height = u16::from_be_bytes([seg[1], seg[2]]) as usize;
                width = u16::from_be_bytes([seg[3], seg[4]]) as usize;
                let n = seg[5] as usize;
                let pixels = u64::from(width as u32).saturating_mul(u64::from(height as u32));
                if (n != 1 && n != 3)
                    || seg.len() < 6 + n * 3
                    || width == 0
                    || height == 0
                    || pixels > MAX_PIXELS
                {
                    return None;
                }
                comps.clear();
                for c in 0..n {
                    let b = &seg[6 + c * 3..9 + c * 3];
                    let h = (b[1] >> 4) as usize;
                    let v = (b[1] & 15) as usize;
                    if !(1..=4).contains(&h) || !(1..=4).contains(&v) || b[2] >= 4 {
                        return None;
                    }
                    comps.push(Comp {
                        id: b[0],
                        h,
                        v,
                        td: 0,
                        ta: 0,
                    });
                }
                sof0 = Some(seg);
            }
            0xC1..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => return None,
            0xDD => {
                if seg.len() < 2 {
                    return None;
                }
                in_restart_interval = u16::from_be_bytes([seg[0], seg[1]]) as usize;
            }
            0xDA => {
                let sof0 = sof0?;
                if seg.is_empty() {
                    return None;
                }
                let ns = seg[0] as usize;
                if ns != comps.len() || seg.len() != 1 + ns * 2 + 3 {
                    return None;
                }
                // ベースライン全スペクトル (Ss=0, Se=63, Ah/Al=0) のみ扱う。
                if seg[1 + ns * 2..] != [0, 63, 0] {
                    return None;
                }
                for s in 0..ns {
                    let cid = seg[1 + s * 2];
                    let tbl = seg[2 + s * 2];
                    let comp = comps.iter_mut().find(|c| c.id == cid)?;
                    comp.td = (tbl >> 4) as usize;
                    comp.ta = (tbl & 15) as usize;
                    if comp.td >= 4
                        || comp.ta >= 4
                        || dc_tables[comp.td].is_none()
                        || ac_tables[comp.ta].is_none()
                    {
                        return None;
                    }
                }
                let hmax = comps.iter().map(|c| c.h).max()?;
                let vmax = comps.iter().map(|c| c.v).max()?;
                let mcus_x = width.div_ceil(hmax * 8);
                let mcus_y = height.div_ceil(vmax * 8);
                return Some(ParsedJpeg {
                    data,
                    app0,
                    dqts,
                    sof0,
                    sos: seg,
                    scan_start: seg_end,
                    mcus_x,
                    mcus_y,
                    in_restart_interval,
                    comps,
                    dc_tables,
                    ac_tables,
                });
            }
            _ => {}
        }
        pos = seg_end;
    }
    None
}

fn decode_blocks(parsed: &ParsedJpeg<'_>) -> Option<Vec<[i16; 64]>> {
    let blocks_per_mcu: usize = parsed.comps.iter().map(|c| c.h * c.v).sum();
    let total_mcus = parsed.mcus_x.checked_mul(parsed.mcus_y)?;
    let total_blocks = total_mcus.checked_mul(blocks_per_mcu)?;
    if total_blocks > MAX_BLOCKS {
        return None;
    }
    let mut blocks = vec![[0i16; 64]; total_blocks];

    let mut br = BitReader::new(parsed.data, parsed.scan_start);
    let mut dc_pred = [0i32; 4];
    let mut block_idx = 0usize;
    let in_ri = parsed.in_restart_interval;

    for mcu_idx in 0..total_mcus {
        if in_ri > 0 && mcu_idx > 0 && mcu_idx.is_multiple_of(in_ri) {
            br.sync_restart()?;
            dc_pred.fill(0);
        }
        for (ci, comp) in parsed.comps.iter().enumerate() {
            let dc = parsed.dc_tables[comp.td].as_ref()?;
            let ac = parsed.ac_tables[comp.ta].as_ref()?;
            for _ in 0..(comp.h * comp.v) {
                let blk = &mut blocks[block_idx];
                block_idx += 1;

                let t = u32::from(dc.decode(&mut br)?);
                if t > 11 {
                    return None;
                }
                let diff = extend(br.get_bits(t), t);
                dc_pred[ci] = dc_pred[ci].checked_add(diff)?;
                blk[0] = i16::try_from(dc_pred[ci]).ok()?;

                let mut k = 1usize;
                while k < 64 {
                    let rs = ac.decode(&mut br)?;
                    let r = usize::from(rs >> 4);
                    let s = u32::from(rs & 15);
                    if s == 0 {
                        if r == 15 {
                            k += 16;
                            continue;
                        }
                        break;
                    }
                    k += r;
                    if k >= 64 || s > 11 {
                        return None;
                    }
                    blk[k] = i16::try_from(extend(br.get_bits(s), s)).ok()?;
                    k += 1;
                }
            }
        }
    }
    Some(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_baseline_rgb(w: u32, h: u32, rgb: &[u8], quality: u8) -> Vec<u8> {
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
            .encode(rgb, w, h, image::ExtendedColorType::Rgb8)
            .unwrap();
        out
    }

    fn photo_rgb(w: u32, h: u32, seed: u32) -> Vec<u8> {
        let mut s = seed;
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let n = (s >> 28) as u8;
                let r = ((x * 255 / w.max(1)) as u8).saturating_add(n);
                let g = ((y * 255 / h.max(1)) as u8).saturating_add(n / 2);
                let b = ((((x + y) * 180) / (w + h).max(1)) as u8)
                    .saturating_add(40)
                    .saturating_add(n);
                rgb.extend_from_slice(&[r, g, b]);
            }
        }
        rgb
    }

    fn count_markers(data: &[u8]) -> (Option<u16>, Vec<u8>) {
        let mut dri = None;
        let mut rsts = Vec::new();
        let mut i = 2usize;
        let mut in_scan = false;
        while i + 1 < data.len() {
            if data[i] != 0xFF {
                i += 1;
                continue;
            }
            let m = data[i + 1];
            if in_scan {
                if m == 0x00 {
                    i += 2;
                    continue;
                }
                if (0xD0..=0xD7).contains(&m) {
                    rsts.push(m);
                    i += 2;
                    continue;
                }
                if m == 0xD9 {
                    break;
                }
                i += 2;
                continue;
            }
            if m == 0xD9 {
                break;
            }
            let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
            if m == 0xDD && len >= 4 {
                dri = Some(u16::from_be_bytes([data[i + 4], data[i + 5]]));
            }
            if m == 0xDA {
                in_scan = true;
            }
            i += 2 + len;
        }
        (dri, rsts)
    }

    #[test]
    fn optimized_jpeg_with_dri_decodes_bit_identically_to_baseline_across_sizes() {
        for (w, h) in [
            (1u32, 1u32),
            (7, 5),
            (8, 8),
            (9, 17),
            (64, 64),
            (133, 99),
            (320, 180),
        ] {
            let rgb = photo_rgb(w, h, w * 31 + h);
            let raw = encode_baseline_rgb(w, h, &rgb, 92);
            let dec_raw = noiria_core::codec::jpeg::decode(&raw).unwrap();

            for strips in [0u16, 4, DEFAULT_RESTART_STRIPS] {
                let opt = optimize(&raw, strips).unwrap();
                let dec_opt = noiria_core::codec::jpeg::decode(&opt).unwrap();
                assert_eq!((dec_opt.width, dec_opt.height), (w, h));
                assert_eq!(
                    dec_opt.rgba, dec_raw.rgba,
                    "{w}x{h} strips={strips}: デコード画素が完全一致するはず"
                );

                // 再最適化（入力に DRI がある JPEG をもう一度最適化）も完全一致すること。
                let reopt = optimize(&opt, strips).unwrap();
                assert_eq!(reopt, opt, "最適化は決定的かつ冪等");
            }
        }
    }

    #[test]
    fn emits_expected_dri_and_rst_sequence_and_shrinks_photo_jpeg() {
        let (w, h) = (640u32, 360u32);
        let rgb = photo_rgb(w, h, 42);
        let raw = encode_baseline_rgb(w, h, &rgb, 92);
        let opt = optimize(&raw, DEFAULT_RESTART_STRIPS).unwrap();

        let (dri, rsts) = count_markers(&opt);
        // 640/8 = 80 MCUs/row, 360/8 = 45 MCU rows -> ceil(45/8)=6 rows/strip -> ri=480, 8 strips (7 RST)
        assert_eq!(dri, Some(480));
        assert_eq!(rsts, [0xD0, 0xD1, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6]);
        assert!(
            opt.len() < raw.len(),
            "最適ハフマンで縮むはず: opt={} raw={}",
            opt.len(),
            raw.len()
        );
        let dec_raw = noiria_core::codec::jpeg::decode(&raw).unwrap();
        let dec_opt = noiria_core::codec::jpeg::decode(&opt).unwrap();
        assert_eq!(dec_opt.rgba, dec_raw.rgba);
    }

    #[test]
    fn handles_solid_color_and_high_entropy_noise_and_extreme_frequencies() {
        let solid = vec![120u8; 128 * 128 * 3];
        let raw_solid = encode_baseline_rgb(128, 128, &solid, 92);
        let opt_solid = optimize(&raw_solid, DEFAULT_RESTART_STRIPS).unwrap();
        assert_eq!(
            noiria_core::codec::jpeg::decode(&opt_solid).unwrap().rgba,
            noiria_core::codec::jpeg::decode(&raw_solid).unwrap().rgba
        );

        // 擬似乱数ノイズ（多数の AC 記号が出る）でも全 1 符号禁止や 16bit 制限を破らないこと。
        let mut s = 99u32;
        let noise: Vec<u8> = (0..128 * 128 * 3)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (s >> 24) as u8
            })
            .collect();
        let raw_noise = encode_baseline_rgb(128, 128, &noise, 95);
        let opt_noise = optimize(&raw_noise, DEFAULT_RESTART_STRIPS).unwrap();
        assert_eq!(
            noiria_core::codec::jpeg::decode(&opt_noise).unwrap().rgba,
            noiria_core::codec::jpeg::decode(&raw_noise).unwrap().rgba
        );

        // 極端な指数頻度（木深さが 16 を大幅に超えるケース）でも Adjust_bits が正しく 16bit 以内に収めること。
        let mut fib = [0u64; 256];
        let (mut a, mut b) = (1u64, 1u64);
        for slot in fib.iter_mut().take(40) {
            *slot = a;
            let c = a.saturating_add(b);
            a = b;
            b = c;
        }
        let tbl = build_optimal_huffman(&fib);
        assert_eq!(tbl.values.len(), 40);
        assert!(tbl.len.iter().all(|&l| l <= 16));
    }

    #[test]
    fn rejects_oversized_or_zero_sof0_dimensions_without_allocating() {
        let base = encode_baseline_rgb(8, 8, &[128u8; 8 * 8 * 3], 92);
        // SOF0 (FF C0) の高さ・幅フィールドを書き換えて細工入力を作る。
        let sof0_pos = base
            .windows(2)
            .position(|w| w == [0xFF, 0xC0])
            .expect("SOF0 marker");
        for (h, w) in [(65535u16, 65535u16), (16384, 16384), (0, 64), (64, 0)] {
            let mut crafted = base.clone();
            crafted[sof0_pos + 5..sof0_pos + 7].copy_from_slice(&h.to_be_bytes());
            crafted[sof0_pos + 7..sof0_pos + 9].copy_from_slice(&w.to_be_bytes());
            assert!(
                optimize(&crafted, DEFAULT_RESTART_STRIPS).is_none(),
                "不正な SOF0 寸法 {w}x{h} は None を返すべき"
            );
        }
    }
}

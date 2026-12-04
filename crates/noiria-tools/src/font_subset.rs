//! TrueType (glyf) フォントのサブセット化（純 Rust・依存なし）。
//!
//! 指定文字が cmap で引くグリフと、`.notdef`・複合グリフの部品だけを元の順序のまま残して GID を
//! 詰め直す。書き出すのはエンジン（`noiria_core::font`）が読む head / hhea / maxp / OS/2 / hmtx /
//! cmap / loca / glyf / name と post (v3.0) だけで、ヒンティング命令とレイアウト系テーブルは
//! 落とす（エンジンはどちらも使わない）。
//!
//! 結果は必ず `noiria_core::font::Font` で読み直し、メトリクス・cmap・アドバンス・ラスタが
//! 元とビット単位で一致しなければ [`subset`] は `Err` を返す（呼び出し側は元フォントを使う）。

use std::collections::BTreeSet;
use std::ops::RangeInclusive;

use anyhow::{Context, Result, bail, ensure};
use noiria_core::font::{Font, rasterize};

/// `--font-subset`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    /// 使用文字 + [`SAFE_RANGES`]。
    #[default]
    Safe,
    /// `Safe` + JIS X 0208 第 1 水準漢字 2,965 字。
    JisL1,
    /// サブセット化しない。
    Off,
}

/// ゲーム内テキストに現れなくても残す範囲（プレイヤー入力やランタイム生成の文字列に備える）。
const SAFE_RANGES: &[RangeInclusive<u32>] = &[
    0x20..=0x7E,     // ASCII 印字可能文字
    0xA0..=0xFF,     // Latin-1 の記号・句読点
    0x2000..=0x206F, // 一般句読点
    0x2100..=0x214F, // 文字様記号
    0x2190..=0x21FF, // 矢印
    0x2200..=0x22FF, // 数学記号
    0x2460..=0x24FF, // 丸数字
    0x2500..=0x257F, // 罫線
    0x25A0..=0x25FF, // 幾何学模様
    0x2600..=0x26FF, // その他の記号
    0x3000..=0x303F, // CJK の記号・句読点
    0x3040..=0x309F, // ひらがな
    0x30A0..=0x30FF, // カタカナ
    0x31F0..=0x31FF, // カタカナ拡張
    0xFF00..=0xFFEF, // 全角英数・半角カナ
];

const JIS_LEVEL1: &str = include_str!("jis_level1.txt");

/// エンジン内蔵のランタイム（KAG 互換層など）が描画しうる文字列。
const RUNTIME_SOURCES: &[&str] = &[
    include_str!("../../../runtime/api.ts"),
    include_str!("../../../runtime/kag/anim.ts"),
    include_str!("../../../runtime/kag/buttons.ts"),
    include_str!("../../../runtime/kag/menu.ts"),
    include_str!("../../../runtime/kag/mhud.ts"),
    include_str!("../../../runtime/kag/mmenu.ts"),
    include_str!("../../../runtime/kag/mod.ts"),
    include_str!("../../../runtime/kag/mtitle.ts"),
    include_str!("../../../runtime/kag/mui.ts"),
    include_str!("../../../runtime/kag/parser.ts"),
    include_str!("../../../runtime/kag/player.ts"),
    include_str!("../../../runtime/kag/tags.ts"),
    include_str!("../../../runtime/kag/ui.ts"),
    include_str!("../../../runtime/kag/vars.ts"),
];

/// サブセットに残す文字集合。`texts` はゲーム内のテキスト資産、`extra` は `--font-extra-chars`。
pub fn charset<'a>(
    mode: Mode,
    texts: impl IntoIterator<Item = &'a str>,
    extra: &str,
) -> BTreeSet<char> {
    let mut set: BTreeSet<char> = texts
        .into_iter()
        .chain(RUNTIME_SOURCES.iter().copied())
        .flat_map(str::chars)
        .chain(extra.chars())
        .collect();
    for r in SAFE_RANGES {
        set.extend(r.clone().filter_map(char::from_u32));
    }
    if mode == Mode::JisL1 {
        set.extend(JIS_LEVEL1.chars().filter(|c| !c.is_whitespace()));
    }
    set
}

const ARG_1_AND_2_ARE_WORDS: u16 = 0x0001;
const WE_HAVE_A_SCALE: u16 = 0x0008;
const MORE_COMPONENTS: u16 = 0x0020;
const WE_HAVE_AN_X_AND_Y_SCALE: u16 = 0x0040;
const WE_HAVE_A_TWO_BY_TWO: u16 = 0x0080;
const WE_HAVE_INSTRUCTIONS: u16 = 0x0100;

fn be16(d: &[u8], off: usize) -> Result<u16> {
    let b = d
        .get(off..off + 2)
        .context("フォントのデータが途中で切れています")?;
    Ok(u16::from_be_bytes([b[0], b[1]]))
}

fn be32(d: &[u8], off: usize) -> Result<u32> {
    let b = d
        .get(off..off + 4)
        .context("フォントのデータが途中で切れています")?;
    Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn put16(d: &mut [u8], off: usize, v: u16) {
    d[off..off + 2].copy_from_slice(&v.to_be_bytes());
}

/// `tag` のテーブルを探す。ディレクトリやテーブル範囲が壊れていれば `Err`。
fn find_table<'a>(font: &'a [u8], tag: &[u8; 4]) -> Result<Option<&'a [u8]>> {
    let num_tables = be16(font, 4)? as usize;
    for i in 0..num_tables {
        let rec = 12 + 16 * i;
        if font
            .get(rec..rec + 4)
            .context("テーブルディレクトリが途中で切れています")?
            == tag
        {
            let off = be32(font, rec + 8)? as usize;
            let len = be32(font, rec + 12)? as usize;
            return off
                .checked_add(len)
                .and_then(|end| font.get(off..end))
                .map(Some)
                .context("テーブルがファイル範囲外を指しています");
        }
    }
    Ok(None)
}

fn required<'a>(font: &'a [u8], tag: &[u8; 4], min_len: usize) -> Result<&'a [u8]> {
    let t = find_table(font, tag)?.with_context(|| {
        format!(
            "必須テーブル '{}' がありません",
            String::from_utf8_lossy(tag)
        )
    })?;
    ensure!(
        t.len() >= min_len,
        "'{}' テーブルが短すぎます",
        String::from_utf8_lossy(tag)
    );
    Ok(t)
}

/// 複合グリフの各部品の (flags の位置, 部品 GID) と、部品記述の終端位置。
type Components = (Vec<(usize, u16)>, usize);

/// 空グリフ・単純グリフは `None`。
fn components(g: &[u8]) -> Result<Option<Components>> {
    if g.is_empty() || (be16(g, 0)? as i16) >= 0 {
        return Ok(None);
    }
    let mut parts = Vec::new();
    let mut pos = 10;
    loop {
        let flags = be16(g, pos)?;
        parts.push((pos, be16(g, pos + 2)?));
        pos += if flags & ARG_1_AND_2_ARE_WORDS != 0 {
            8
        } else {
            6
        };
        pos += if flags & WE_HAVE_A_SCALE != 0 {
            2
        } else if flags & WE_HAVE_AN_X_AND_Y_SCALE != 0 {
            4
        } else if flags & WE_HAVE_A_TWO_BY_TWO != 0 {
            8
        } else {
            0
        };
        ensure!(pos <= g.len(), "複合グリフが途中で切れています");
        if flags & MORE_COMPONENTS == 0 {
            return Ok(Some((parts, pos)));
        }
    }
}

/// ヒンティング命令を落とし、複合グリフの部品 GID を `new_id` で付け替える。
fn rewrite_glyph(g: &[u8], new_id: &[u16]) -> Result<Vec<u8>> {
    if g.is_empty() {
        return Ok(Vec::new());
    }
    if let Some((parts, end)) = components(g)? {
        let mut out = g[..end].to_vec();
        for (pos, gid) in parts {
            let flags = be16(&out, pos)? & !WE_HAVE_INSTRUCTIONS;
            put16(&mut out, pos, flags);
            put16(&mut out, pos + 2, new_id[gid as usize]);
        }
        return Ok(out);
    }
    let ilen_pos = 10 + 2 * be16(g, 0)? as usize;
    let ilen = be16(g, ilen_pos)? as usize;
    let rest = g
        .get(ilen_pos + 2 + ilen..)
        .context("グリフの命令列が途中で切れています")?;
    let mut out = Vec::with_capacity(ilen_pos + 2 + rest.len());
    out.extend_from_slice(&g[..ilen_pos]);
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(rest);
    Ok(out)
}

/// `font`（単体 TrueType）を `chars` だけを含むサブセットにする。エンジンで読み直した結果が
/// 元と一致しない・入力が壊れている・CFF / TTC などの非対応形式なら `Err`。
pub fn subset(font: &[u8], chars: &BTreeSet<char>) -> Result<Vec<u8>> {
    ensure!(
        matches!(be32(font, 0)?, 0x0001_0000 | 0x7472_7565),
        "TrueType (glyf) 形式の単体フォントだけをサブセット化できます"
    );
    let original = Font::from_bytes(font.to_vec(), 0).context("元のフォントを読めません")?;
    let head = required(font, b"head", 54)?;
    let hhea = required(font, b"hhea", 36)?;
    let maxp = required(font, b"maxp", 6)?;
    let hmtx = required(font, b"hmtx", 0)?;
    let loca = required(font, b"loca", 0)?;
    let glyf = required(font, b"glyf", 0)?;
    let num_glyphs = be16(maxp, 4)? as usize;
    let long_loca = match be16(head, 50)? {
        0 => false,
        1 => true,
        v => bail!("indexToLocFormat が不正です: {v}"),
    };
    let glyph = |gid: usize| -> Result<&[u8]> {
        let (start, end) = if long_loca {
            (
                be32(loca, 4 * gid)? as usize,
                be32(loca, 4 * gid + 4)? as usize,
            )
        } else {
            (
                2 * be16(loca, 2 * gid)? as usize,
                2 * be16(loca, 2 * gid + 2)? as usize,
            )
        };
        if end <= start {
            return Ok(&[]);
        }
        glyf.get(start..end)
            .context("loca が glyf の範囲外を指しています")
    };
    let num_h_metrics = be16(hhea, 34)? as usize;
    ensure!(num_h_metrics >= 1, "numberOfHMetrics が 0 です");
    let metric = |gid: usize| -> Result<(u16, u16)> {
        if gid < num_h_metrics {
            Ok((be16(hmtx, 4 * gid)?, be16(hmtx, 4 * gid + 2)?))
        } else {
            Ok((
                be16(hmtx, 4 * (num_h_metrics - 1))?,
                be16(hmtx, 4 * num_h_metrics + 2 * (gid - num_h_metrics))?,
            ))
        }
    };

    let mapped: Vec<(char, u16)> = chars
        .iter()
        .filter_map(|&c| original.glyph_id(c).map(|g| (c, g)))
        .collect();
    let mut keep = vec![false; num_glyphs];
    let mut stack: Vec<u16> = std::iter::once(0)
        .chain(mapped.iter().map(|&(_, g)| g))
        .collect();
    while let Some(g) = stack.pop() {
        let g = g as usize;
        ensure!(g < num_glyphs, "存在しないグリフ {g} を参照しています");
        if std::mem::replace(&mut keep[g], true) {
            continue;
        }
        if let Some((parts, _)) = components(glyph(g)?)? {
            stack.extend(parts.iter().map(|&(_, c)| c));
        }
    }
    let old_ids: Vec<usize> = (0..num_glyphs).filter(|&g| keep[g]).collect();
    let mut new_id = vec![0u16; num_glyphs];
    for (n, &g) in old_ids.iter().enumerate() {
        new_id[g] = n as u16;
    }

    let mut new_glyf = Vec::new();
    let mut offsets = vec![0usize];
    let mut metrics = Vec::with_capacity(old_ids.len());
    for &g in &old_ids {
        new_glyf.extend(rewrite_glyph(glyph(g)?, &new_id)?);
        if new_glyf.len() % 2 == 1 {
            new_glyf.push(0);
        }
        offsets.push(new_glyf.len());
        metrics.push(metric(g)?);
    }
    let short_loca = new_glyf.len() <= 2 * 0xFFFF;
    let new_loca: Vec<u8> = if short_loca {
        offsets
            .iter()
            .flat_map(|&o| ((o / 2) as u16).to_be_bytes())
            .collect()
    } else {
        let mut v = Vec::with_capacity(offsets.len() * 4);
        for &o in &offsets {
            v.extend(
                u32::try_from(o)
                    .context("glyf が大きすぎます")?
                    .to_be_bytes(),
            );
        }
        v
    };

    // 末尾の同じアドバンスの並びは lsb だけの配列にまとめる（hmtx 仕様）。
    let last_adv = metrics.last().map_or(0, |m| m.0);
    let n_hm = metrics.len() - metrics.iter().rev().take_while(|m| m.0 == last_adv).count() + 1;
    let mut new_hmtx = Vec::with_capacity(4 * metrics.len());
    for (i, &(adv, lsb)) in metrics.iter().enumerate() {
        if i < n_hm {
            new_hmtx.extend(adv.to_be_bytes());
        }
        new_hmtx.extend(lsb.to_be_bytes());
    }

    let map: Vec<(u32, u16)> = mapped
        .iter()
        .map(|&(c, g)| (c as u32, new_id[g as usize]))
        .collect();

    let mut new_head = head.to_vec();
    new_head[8..12].fill(0);
    put16(&mut new_head, 50, u16::from(!short_loca));
    let mut new_hhea = hhea.to_vec();
    put16(&mut new_hhea, 34, n_hm as u16);
    let mut new_maxp = maxp.to_vec();
    put16(&mut new_maxp, 4, old_ids.len() as u16);
    let mut post = find_table(font, b"post")?
        .and_then(|p| p.get(..32))
        .map_or_else(|| vec![0; 32], <[u8]>::to_vec);
    post[..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());

    let mut tables = vec![
        (*b"head", new_head),
        (*b"hhea", new_hhea),
        (*b"maxp", new_maxp),
        (*b"hmtx", new_hmtx),
        (*b"cmap", cmap_table(&map)?),
        (*b"loca", new_loca),
        (*b"glyf", new_glyf),
        (*b"post", post),
    ];
    if let Some(os2) = find_table(font, b"OS/2")? {
        let mut os2 = os2.to_vec();
        let bmp = || map.iter().map(|&(c, _)| c).filter(|&c| c <= 0xFFFF);
        if os2.len() >= 68
            && let (Some(first), Some(last)) = (bmp().min(), bmp().max())
        {
            put16(&mut os2, 64, first as u16);
            put16(&mut os2, 66, last as u16);
        }
        tables.push((*b"OS/2", os2));
    }
    if let Some(name) = find_table(font, b"name")? {
        tables.push((*b"name", name.to_vec()));
    }
    let out = assemble(tables);
    verify(&original, &out, chars, &mapped, &new_id)?;
    Ok(out)
}

/// (3,1) format 4（BMP）と、BMP 外があれば (3,10) format 12（全域）の cmap。
fn cmap_table(map: &[(u32, u16)]) -> Result<Vec<u8>> {
    let consecutive = |prev: (u32, u32, u16), c: u32, g: u16| {
        c == prev.1 + 1 && u32::from(g) == u32::from(prev.2) + (c - prev.0)
    };
    let mut segs: Vec<(u32, u32, u16)> = Vec::new();
    for &(c, g) in map.iter().filter(|&&(c, _)| c < 0xFFFF) {
        match segs.last_mut() {
            Some(s) if consecutive(*s, c, g) => s.1 = c,
            _ => segs.push((c, c, g)),
        }
    }
    segs.push((0xFFFF, 0xFFFF, 0));
    let seg_count = segs.len();
    let fmt4_len = 16 + 8 * seg_count;
    ensure!(
        fmt4_len <= 0xFFFF,
        "cmap format 4 に収まりません（区間 {seg_count} 個）"
    );
    let selector = seg_count.ilog2();
    let search_range = 2u16 << selector;
    let mut fmt4 = Vec::with_capacity(fmt4_len);
    for v in [
        4,
        fmt4_len as u16,
        0,
        2 * seg_count as u16,
        search_range,
        selector as u16,
        2 * seg_count as u16 - search_range,
    ] {
        fmt4.extend(v.to_be_bytes());
    }
    fmt4.extend(segs.iter().flat_map(|s| (s.1 as u16).to_be_bytes()));
    fmt4.extend([0, 0]);
    fmt4.extend(segs.iter().flat_map(|s| (s.0 as u16).to_be_bytes()));
    fmt4.extend(
        segs.iter()
            .flat_map(|s| s.2.wrapping_sub(s.0 as u16).to_be_bytes()),
    );
    fmt4.resize(fmt4_len, 0);

    let mut subtables = vec![((3u16, 1u16), fmt4)];
    if map.iter().any(|&(c, _)| c > 0xFFFF) {
        let mut groups: Vec<(u32, u32, u16)> = Vec::new();
        for &(c, g) in map {
            match groups.last_mut() {
                Some(s) if consecutive(*s, c, g) => s.1 = c,
                _ => groups.push((c, c, g)),
            }
        }
        let mut fmt12 = Vec::with_capacity(16 + 12 * groups.len());
        fmt12.extend(12u16.to_be_bytes());
        fmt12.extend(0u16.to_be_bytes());
        fmt12.extend(((16 + 12 * groups.len()) as u32).to_be_bytes());
        fmt12.extend(0u32.to_be_bytes());
        fmt12.extend((groups.len() as u32).to_be_bytes());
        for (start, end, g) in groups {
            fmt12.extend(start.to_be_bytes());
            fmt12.extend(end.to_be_bytes());
            fmt12.extend(u32::from(g).to_be_bytes());
        }
        subtables.push(((3, 10), fmt12));
    }

    let mut out = Vec::new();
    out.extend(0u16.to_be_bytes());
    out.extend((subtables.len() as u16).to_be_bytes());
    let mut offset = 4 + 8 * subtables.len();
    for ((platform, encoding), data) in &subtables {
        out.extend(platform.to_be_bytes());
        out.extend(encoding.to_be_bytes());
        out.extend((offset as u32).to_be_bytes());
        offset += data.len();
    }
    for (_, data) in subtables {
        out.extend(data);
    }
    Ok(out)
}

fn checksum(data: &[u8]) -> u32 {
    let (words, tail) = data.as_chunks::<4>();
    let mut last = [0u8; 4];
    last[..tail.len()].copy_from_slice(tail);
    words
        .iter()
        .chain(std::iter::once(&last))
        .fold(0u32, |s, w| s.wrapping_add(u32::from_be_bytes(*w)))
}

/// テーブル群を sfnt に並べ、各チェックサムと head.checkSumAdjustment を埋める。
fn assemble(mut tables: Vec<([u8; 4], Vec<u8>)>) -> Vec<u8> {
    tables.sort_by_key(|t| t.0);
    let n = tables.len();
    let selector = n.ilog2();
    let search_range = 16usize << selector;
    let mut out = Vec::new();
    out.extend(0x0001_0000u32.to_be_bytes());
    for v in [n, search_range, selector as usize, 16 * n - search_range] {
        out.extend((v as u16).to_be_bytes());
    }
    let mut offset = 12 + 16 * n;
    let mut head_offset = None;
    for (tag, data) in &tables {
        if tag == b"head" {
            head_offset = Some(offset);
        }
        out.extend(tag);
        out.extend(checksum(data).to_be_bytes());
        out.extend((offset as u32).to_be_bytes());
        out.extend((data.len() as u32).to_be_bytes());
        offset += data.len().next_multiple_of(4);
    }
    for (_, data) in &tables {
        out.extend(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    if let Some(h) = head_offset {
        let adjustment = 0xB1B0_AFBAu32.wrapping_sub(checksum(&out));
        out[h + 8..h + 12].copy_from_slice(&adjustment.to_be_bytes());
    }
    out
}

/// サブセットをエンジンで読み直し、元フォントと同じ描画結果になることを確かめる。
fn verify(
    original: &Font,
    subset: &[u8],
    chars: &BTreeSet<char>,
    mapped: &[(char, u16)],
    new_id: &[u16],
) -> Result<()> {
    let sub = Font::from_bytes(subset.to_vec(), 0).context("サブセットを読み直せません")?;
    ensure!(
        sub.family_name() == original.family_name()
            && sub.units_per_em() == original.units_per_em()
            && (sub.ascent(), sub.descent(), sub.line_gap())
                == (original.ascent(), original.descent(), original.line_gap()),
        "サブセットのファミリ名・メトリクスが元と一致しません"
    );
    let scale = 32.0 / f32::from(original.units_per_em().max(1));
    let raster = |f: &Font, g: u16| f.outline(g).ok().map(|o| rasterize(&o, scale));
    ensure!(
        raster(&sub, 0) == raster(original, 0),
        ".notdef のラスタが一致しません"
    );
    let mut mapped = mapped.iter().peekable();
    for &c in chars {
        let Some(&(_, g)) = mapped.next_if(|m| m.0 == c) else {
            ensure!(
                sub.glyph_id(c).is_none(),
                "U+{:04X} が元に無いのにサブセットで引けます",
                c as u32
            );
            continue;
        };
        let ng = new_id[g as usize];
        ensure!(
            sub.glyph_id(c) == Some(ng),
            "U+{:04X} の cmap が一致しません",
            c as u32
        );
        ensure!(
            sub.advance(ng) == original.advance(g),
            "U+{:04X} のアドバンスが一致しません",
            c as u32
        );
        ensure!(
            raster(&sub, ng) == raster(original, g),
            "U+{:04X} のラスタが一致しません",
            c as u32
        );
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const ON_CURVE: u8 = 1;

    fn simple_glyph(points: &[(i16, i16)], instructions: &[u8]) -> Vec<u8> {
        let mut g = Vec::new();
        g.extend(1i16.to_be_bytes());
        let xs = points.iter().map(|p| p.0);
        let ys = points.iter().map(|p| p.1);
        for v in [
            xs.clone().min().unwrap(),
            ys.clone().min().unwrap(),
            xs.max().unwrap(),
            ys.max().unwrap(),
        ] {
            g.extend(v.to_be_bytes());
        }
        g.extend((points.len() as u16 - 1).to_be_bytes());
        g.extend((instructions.len() as u16).to_be_bytes());
        g.extend(instructions);
        g.extend(std::iter::repeat_n(ON_CURVE, points.len()));
        let mut prev = (0i16, 0i16);
        for &(x, _) in points {
            g.extend((x - prev.0).to_be_bytes());
            prev.0 = x;
        }
        for &(_, y) in points {
            g.extend((y - prev.1).to_be_bytes());
            prev.1 = y;
        }
        g
    }

    /// 部品 (GID, dx, dy, 一様スケール)。`instructions` は最後の部品に付ける。
    fn composite_glyph(parts: &[(u16, i16, i16, Option<f32>)], instructions: &[u8]) -> Vec<u8> {
        let mut g = Vec::new();
        g.extend((-1i16).to_be_bytes());
        g.extend([0u8; 8]);
        for (i, &(gid, dx, dy, scale)) in parts.iter().enumerate() {
            let last = i + 1 == parts.len();
            let mut flags = ARG_1_AND_2_ARE_WORDS | 0x0002;
            if scale.is_some() {
                flags |= WE_HAVE_A_SCALE;
            }
            if !last {
                flags |= MORE_COMPONENTS;
            }
            if last && !instructions.is_empty() {
                flags |= WE_HAVE_INSTRUCTIONS;
            }
            g.extend(flags.to_be_bytes());
            g.extend(gid.to_be_bytes());
            g.extend(dx.to_be_bytes());
            g.extend(dy.to_be_bytes());
            if let Some(s) = scale {
                g.extend(((s * 16384.0) as i16).to_be_bytes());
            }
        }
        if !instructions.is_empty() {
            g.extend((instructions.len() as u16).to_be_bytes());
            g.extend(instructions);
        }
        g
    }

    fn name_table(family: &str) -> Vec<u8> {
        let utf16: Vec<u8> = family.encode_utf16().flat_map(u16::to_be_bytes).collect();
        let mut n = Vec::new();
        for v in [0u16, 1, 18, 3, 1, 0x409, 1, utf16.len() as u16, 0] {
            n.extend(v.to_be_bytes());
        }
        n.extend(utf16);
        n
    }

    /// 長形式 loca の合成フォント。全グリフに命令を付けた元フォントとして使う。
    fn build_font(glyphs: &[Vec<u8>], advances: &[u16], map: &[(u32, u16)]) -> Vec<u8> {
        let mut head = vec![0u8; 54];
        head[..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
        put16(&mut head, 18, 1000);
        put16(&mut head, 50, 1);
        let mut hhea = vec![0u8; 36];
        hhea[..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        put16(&mut hhea, 4, 800);
        put16(&mut hhea, 6, (-200i16) as u16);
        put16(&mut hhea, 8, 90);
        put16(&mut hhea, 34, advances.len() as u16);
        let mut maxp = vec![0u8; 6];
        maxp[..4].copy_from_slice(&0x0000_5000u32.to_be_bytes());
        put16(&mut maxp, 4, glyphs.len() as u16);
        let hmtx: Vec<u8> = advances
            .iter()
            .flat_map(|&a| [a.to_be_bytes(), 7u16.to_be_bytes()].concat())
            .collect();
        let mut glyf = Vec::new();
        let mut loca = vec![0u8; 4];
        for g in glyphs {
            glyf.extend(g);
            loca.extend((glyf.len() as u32).to_be_bytes());
        }
        let mut os2 = vec![0u8; 96];
        put16(&mut os2, 0, 4);
        assemble(vec![
            (*b"head", head),
            (*b"hhea", hhea),
            (*b"maxp", maxp),
            (*b"hmtx", hmtx),
            (*b"cmap", cmap_table(map).unwrap()),
            (*b"loca", loca),
            (*b"glyf", glyf),
            (*b"name", name_table("Subset Test")),
            (*b"OS/2", os2),
            (*b"fpgm", vec![0xB0; 40]),
        ])
    }

    pub(crate) const EMOJI: char = '\u{1F600}';

    pub(crate) fn sample_font() -> Vec<u8> {
        let hint = [0xB0, 0x01, 0x2C];
        let square = |s: i16| vec![(0, 0), (s, 0), (s, s), (0, s)];
        let glyphs = vec![
            simple_glyph(&square(500), &hint),                    // 0 .notdef
            simple_glyph(&[(0, 0), (600, 0), (300, 700)], &hint), // 1 'A'
            simple_glyph(&square(200), &hint),                    // 2 部品専用
            composite_glyph(&[(1, 100, 0, None), (2, 0, 300, Some(0.5))], &hint), // 3 'B'
            composite_glyph(&[(3, 0, 50, None)], &[]),            // 4 'C'（入れ子）
            simple_glyph(&square(800), &hint),                    // 5 'D'
            simple_glyph(&[(0, 0), (900, 100), (450, 900)], &[]), // 6 U+1F600
            simple_glyph(&square(100), &hint),                    // 7 'E'
        ];
        let map = [
            ('A' as u32, 1),
            ('B' as u32, 3),
            ('C' as u32, 4),
            ('D' as u32, 5),
            ('E' as u32, 7),
            (EMOJI as u32, 6),
        ];
        build_font(&glyphs, &[500, 600, 200, 700, 700, 800, 1000, 1000], &map)
    }

    fn cmap_records(font: &[u8]) -> Vec<(u16, u16)> {
        let cmap = find_table(font, b"cmap").unwrap().unwrap();
        (0..be16(cmap, 2).unwrap() as usize)
            .map(|i| {
                (
                    be16(cmap, 4 + 8 * i).unwrap(),
                    be16(cmap, 6 + 8 * i).unwrap(),
                )
            })
            .collect()
    }

    #[test]
    fn keeps_composite_closure_and_renders_identically() {
        let font = sample_font();
        let chars: BTreeSet<char> = ['A', 'C', EMOJI, 'Z'].into_iter().collect();
        let out = subset(&font, &chars).unwrap();
        assert!(out.len() < font.len());
        assert_eq!(checksum(&out), 0xB1B0_AFBA, "head.checkSumAdjustment");

        let original = Font::from_bytes(font, 0).unwrap();
        let sub = Font::from_bytes(out.clone(), 0).unwrap();
        // .notdef, A, 部品 2, B（C の部品）, C, U+1F600
        assert_eq!(sub.num_glyphs(), 6);
        assert_eq!(sub.family_name(), "Subset Test");
        for c in ['B', 'D', 'E', 'Z'] {
            assert_eq!(sub.glyph_id(c), None, "{c}");
        }
        let scale = 48.0 / 1000.0;
        for c in ['A', 'C', EMOJI] {
            let (g, ng) = (original.glyph_id(c).unwrap(), sub.glyph_id(c).unwrap());
            assert_eq!(sub.advance(ng), original.advance(g));
            let a = rasterize(&original.outline(g).unwrap(), scale);
            let b = rasterize(&sub.outline(ng).unwrap(), scale);
            assert!(a == b, "{c}");
        }
        assert_eq!(cmap_records(&out), [(3, 1), (3, 10)]);
        assert!(find_table(&out, b"fpgm").unwrap().is_none());
        let head = find_table(&out, b"head").unwrap().unwrap();
        assert_eq!(be16(head, 50).unwrap(), 0, "小さいので短形式 loca");
    }

    #[test]
    fn bmp_only_subset_has_a_single_format4_cmap_and_compact_hmtx() {
        let font = sample_font();
        let chars: BTreeSet<char> = ['D', 'E'].into_iter().collect();
        let out = subset(&font, &chars).unwrap();
        assert_eq!(cmap_records(&out), [(3, 1)]);
        let sub = Font::from_bytes(out.clone(), 0).unwrap();
        assert_eq!(sub.num_glyphs(), 3);
        // アドバンスは 500, 800, 1000 → 全部違うので 3 個。
        let hhea = find_table(&out, b"hhea").unwrap().unwrap();
        assert_eq!(be16(hhea, 34).unwrap(), 3);
        let all: BTreeSet<char> = ['A', 'B', 'C', 'D', 'E', EMOJI].into_iter().collect();
        let full = subset(&font, &all).unwrap();
        // 末尾の 1000, 1000（U+1F600 と E）はまとまる。
        let hhea = find_table(&full, b"hhea").unwrap().unwrap();
        assert_eq!(be16(hhea, 34).unwrap(), 7);
    }

    #[test]
    fn instructions_are_stripped_and_component_ids_remapped() {
        let simple = simple_glyph(&[(0, 0), (10, 0), (5, 9)], &[1, 2, 3, 4]);
        let out = rewrite_glyph(&simple, &[]).unwrap();
        assert_eq!(out.len(), simple.len() - 4);
        assert_eq!(be16(&out, 12).unwrap(), 0);

        let comp = composite_glyph(&[(5, 1, 2, None), (9, 3, 4, Some(0.25))], &[7, 7, 7]);
        let mut new_id = vec![0u16; 10];
        new_id[5] = 1;
        new_id[9] = 2;
        let out = rewrite_glyph(&comp, &new_id).unwrap();
        assert_eq!(out.len(), comp.len() - 5);
        let (parts, end) = components(&out).unwrap().unwrap();
        assert_eq!(end, out.len());
        assert_eq!(parts.iter().map(|p| p.1).collect::<Vec<_>>(), [1, 2]);
        assert!(
            parts
                .iter()
                .all(|&(pos, _)| be16(&out, pos).unwrap() & WE_HAVE_INSTRUCTIONS == 0)
        );
    }

    #[test]
    fn malformed_fonts_return_err_without_panicking() {
        let font = sample_font();
        let chars: BTreeSet<char> = ['A', 'B', 'C', EMOJI].into_iter().collect();
        for len in 0..font.len() {
            let _ = subset(&font[..len], &chars);
        }
        let mut seed = 0x1234_5678u64;
        for _ in 0..3000 {
            let mut bad = font.clone();
            for _ in 0..3 {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let i = (seed >> 33) as usize % bad.len();
                bad[i] = (seed >> 13) as u8;
            }
            let _ = subset(&bad, &chars);
        }
        assert!(subset(b"OTTO\0\0\0\0\0\0\0\0", &chars).is_err());
        assert!(subset(b"ttcf\0\0\0\0\0\0\0\0", &chars).is_err());
    }

    #[test]
    fn charset_modes_cover_the_safe_base_and_jis_level1() {
        let safe = charset(Mode::Safe, ["本日は晴天"], "♪");
        for c in ['A', '~', 'あ', 'ヴ', '！', '①', '→', '本', '晴', '♪', '「'] {
            assert!(safe.contains(&c), "{c}");
        }
        assert!(!safe.contains(&'亜'));
        let jis: Vec<char> = JIS_LEVEL1.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(jis.len(), 2965);
        assert_eq!((jis[0], jis[2964]), ('亜', '腕'));
        assert!(jis.iter().all(|c| ('\u{4E00}'..='\u{9FFF}').contains(c)));
        let l1 = charset(Mode::JisL1, [], "");
        assert!(jis.iter().all(|c| l1.contains(c)));
    }

    /// 実フォント（ShipporiMincho / YujiSyuku など）での検証。
    /// `NOIRIA_SUBSET_FONTS` に TTF のパスを OS のパス区切りで並べて
    /// `cargo test -p noiria-tools font_subset -- --ignored` で走らせる。
    #[test]
    #[ignore]
    fn real_fonts_subset_and_verify() {
        let Some(list) = std::env::var_os("NOIRIA_SUBSET_FONTS") else {
            return;
        };
        let text = "吾輩は猫である。名前はまだ無い。どこで生れたかとんと見当がつかぬ。";
        for path in std::env::split_paths(&list) {
            let font = std::fs::read(&path).unwrap();
            for mode in [Mode::Safe, Mode::JisL1] {
                let chars = charset(mode, [text], "");
                let started = std::time::Instant::now();
                let out = subset(&font, &chars).unwrap();
                println!(
                    "{} {mode:?}: {} -> {} バイト ({:.1}%), {:?}",
                    path.display(),
                    font.len(),
                    out.len(),
                    out.len() as f64 / font.len() as f64 * 100.0,
                    started.elapsed()
                );
                assert!(out.len() < font.len());
            }
        }
    }
}

//! 純関数コンポジタ。Scene のスナップショットを 1 フレームの Pixmap に合成する。
//! 状態遷移（トランジション完了時のページスワップ等）は呼び出し側の責務。

use std::sync::Arc;
use std::time::Instant;

use crate::pixmap::{Pixmap, Rect};
use crate::scene::{Layer, LayerMap, Scene};
use crate::text::{GlyphRaster, RasterText};
use crate::transition::TransMethod;

/// 再利用する作業バッファ（毎フレームの確保を避ける）。
/// `fore` は通常描画時に `PrefixCache` のチェックポイントとして共用し、`back` は
/// トランジション中のみ確保・終了時に解放することで、常駐する全画面バッファ数を最小化する。
pub struct ComposeBufs {
    fore: Pixmap,
    back: Pixmap,
    cached_revision: Option<u64>,
    prefix: PrefixCache,
    /// `compose` の出力先。
    frame: Pixmap,
    /// `frame` が `prefix.prev`（`prefix.prev_offset` で描いたもの）の合成結果をそのまま保持しているか。
    /// 真のときだけ前回との差分（ダーティ矩形）だけを描き直せる。
    frame_valid: bool,
}

struct LayerSig {
    id: u32,
    x: i32,
    y: i32,
    opacity: u8,
    crop: Option<u32>,
    pixmap: Option<Arc<Pixmap>>,
    text: Option<(Arc<RasterText>, u32)>,
}

impl LayerSig {
    fn of(id: u32, layer: &Layer, now: Instant, offset: (i32, i32)) -> Self {
        let (ex, ey, eo) = effective_transform(layer, now);
        LayerSig {
            id,
            x: ex + offset.0,
            y: ey + offset.1,
            opacity: eo,
            crop: layer.effective_crop(now),
            pixmap: layer.pixmap.clone(),
            text: layer.text.as_ref().map(|t| {
                let total = t.raster.glyphs.len();
                (t.raster.clone(), t.reveal.visible_glyphs(total, now) as u32)
            }),
        }
    }

    /// このレイヤが描く画素を必ず含む矩形（フレーム外へはみ出しうる）。
    fn extent(&self) -> Bounds {
        if self.opacity == 0 {
            return Bounds::EMPTY;
        }
        let mut b = Bounds::EMPTY;
        if let Some(p) = &self.pixmap {
            let w = p.width.min(self.crop.unwrap_or(u32::MAX));
            b = b.union(Bounds::at(self.x, self.y, w, p.height));
        }
        b.union(self.text_extent())
    }

    fn text_extent(&self) -> Bounds {
        match &self.text {
            Some((raster, visible)) => raster
                .glyphs
                .iter()
                .take(*visible as usize)
                .fold(Bounds::EMPTY, |b, g| b.union(self.glyph_bounds(raster, g))),
            None => Bounds::EMPTY,
        }
    }

    fn glyph_bounds(&self, raster: &RasterText, g: &GlyphRaster) -> Bounds {
        Bounds::at(
            self.x + raster.margin_x + g.x,
            self.y + raster.margin_y + g.y,
            g.pixmap.width,
            g.pixmap.height,
        )
    }

    /// 同じレイヤ id の前回の状態 `prev` から描画結果が変わりうる矩形。位置・不透明度・絵が同じなら、
    /// 見えるグリフのうち出入りしたもの・差し替わったものの範囲に限る（文字送り・追記）。
    fn changed_since(&self, prev: &LayerSig) -> Bounds {
        let same_frame = self.x == prev.x
            && self.y == prev.y
            && self.opacity == prev.opacity
            && self.crop == prev.crop
            && match (&self.pixmap, &prev.pixmap) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            };
        if !same_frame {
            return self.extent().union(prev.extent());
        }
        if self.opacity == 0 {
            return Bounds::EMPTY;
        }
        let (Some((a, n)), Some((b, m))) = (&self.text, &prev.text) else {
            return self.text_extent().union(prev.text_extent());
        };
        if (a.margin_x, a.margin_y) != (b.margin_x, b.margin_y) {
            return self.text_extent().union(prev.text_extent());
        }
        let (n, m) = (*n as usize, *m as usize);
        let from = if Arc::ptr_eq(a, b) { n.min(m) } else { 0 };
        let mut acc = Bounds::EMPTY;
        for i in from..n.max(m) {
            let ga = a.glyphs.get(i).filter(|_| i < n);
            let gb = b.glyphs.get(i).filter(|_| i < m);
            if let (Some(x), Some(y)) = (ga, gb)
                && (x.x, x.y) == (y.x, y.y)
                && Arc::ptr_eq(&x.pixmap, &y.pixmap)
            {
                continue;
            }
            if let Some(g) = ga {
                acc = acc.union(self.glyph_bounds(a, g));
            }
            if let Some(g) = gb {
                acc = acc.union(prev.glyph_bounds(b, g));
            }
        }
        acc
    }

    fn same(&self, o: &LayerSig) -> bool {
        self.id == o.id
            && self.x == o.x
            && self.y == o.y
            && self.opacity == o.opacity
            && self.crop == o.crop
            && match (&self.pixmap, &o.pixmap) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
            && match (&self.text, &o.text) {
                (None, None) => true,
                (Some((a, n)), Some((b, m))) => Arc::ptr_eq(a, b) && n == m,
                _ => false,
            }
    }
}

/// 半開区間 `[x0, x1) x [y0, y1)` の矩形。空は `x0 >= x1 || y0 >= y1`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bounds {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

impl Bounds {
    const EMPTY: Bounds = Bounds {
        x0: i32::MAX,
        y0: i32::MAX,
        x1: i32::MIN,
        y1: i32::MIN,
    };

    fn at(x: i32, y: i32, w: u32, h: u32) -> Bounds {
        Bounds {
            x0: x,
            y0: y,
            x1: x.saturating_add(w.min(i32::MAX as u32) as i32),
            y1: y.saturating_add(h.min(i32::MAX as u32) as i32),
        }
    }

    fn is_empty(&self) -> bool {
        self.x0 >= self.x1 || self.y0 >= self.y1
    }

    fn union(self, o: Bounds) -> Bounds {
        if o.is_empty() {
            return self;
        }
        if self.is_empty() {
            return o;
        }
        Bounds {
            x0: self.x0.min(o.x0),
            y0: self.y0.min(o.y0),
            x1: self.x1.max(o.x1),
            y1: self.y1.max(o.y1),
        }
    }

    /// `w`x`h` のフレームへ切り詰めた矩形。空なら None。
    fn clip(self, w: u32, h: u32) -> Option<Rect> {
        let x0 = self.x0.max(0);
        let y0 = self.y0.max(0);
        let x1 = self.x1.min(w.min(i32::MAX as u32) as i32);
        let y1 = self.y1.min(h.min(i32::MAX as u32) as i32);
        (x0 < x1 && y0 < y1).then(|| Rect {
            x: x0 as u32,
            y: y0 as u32,
            w: (x1 - x0) as u32,
            h: (y1 - y0) as u32,
        })
    }
}

/// 前回の合成からの変化。
enum Damage {
    None,
    Region(Rect),
    Full,
}

/// 前回と今回のレイヤ署名列（どちらも描画順）から、描き直しが要る範囲を求める。
/// 各レイヤの合成は画素ごとに独立なので、変化したレイヤの新旧の描画範囲の外は前回と同じ画素になる。
fn damage_between(prev: &[LayerSig], cur: &[LayerSig], w: u32, h: u32) -> Damage {
    let in_cur = |id: u32| cur.iter().find(|s| s.id == id);
    let in_prev = |id: u32| prev.iter().find(|s| s.id == id);
    // 両方にあるレイヤ同士の前後関係が入れ替わると、重なりの画素がどこで変わるかを追わない（z の変更はまれ）。
    let kept_prev = prev.iter().filter(|s| in_cur(s.id).is_some()).map(|s| s.id);
    let kept_cur = cur.iter().filter(|s| in_prev(s.id).is_some()).map(|s| s.id);
    if !kept_prev.eq(kept_cur) {
        return Damage::Full;
    }
    let mut b = Bounds::EMPTY;
    for p in prev {
        b = b.union(match in_cur(p.id) {
            Some(c) if c.same(p) => Bounds::EMPTY,
            Some(c) => c.changed_since(p),
            None => p.extent(),
        });
    }
    for c in cur {
        if in_prev(c.id).is_none() {
            b = b.union(c.extent());
        }
    }
    match b.clip(w, h) {
        None => Damage::None,
        Some(r) => Damage::Region(r),
    }
}

struct PrefixCache {
    prev: Vec<LayerSig>,
    cur: Vec<LayerSig>,
    order: Vec<(i32, u32)>,
    prev_offset: (i32, i32),
    /// `fore` バッファが保持している下層チェックポイントの層数（0 = 無効）。
    len: usize,
}

impl ComposeBufs {
    pub fn new(_width: u32, _height: u32) -> Self {
        Self {
            fore: Pixmap::new(0, 0),
            back: Pixmap::new(0, 0),
            cached_revision: None,
            prefix: PrefixCache {
                prev: Vec::new(),
                cur: Vec::new(),
                order: Vec::new(),
                prev_offset: (0, 0),
                len: 0,
            },
            frame: Pixmap::new(0, 0),
            frame_valid: false,
        }
    }

    /// シーンを内部のフレームへ合成し、そのフレームと「前回の `compose` の結果から変わった矩形」を返す
    /// （None = 1 画素も変わっていない。トランジション中やサイズ変更時は全面）。
    /// 変化が小さければ、その矩形だけを全レイヤで描き直す（結果は全面の合成と画素単位で一致する）。
    pub fn compose(&mut self, scene: &Scene, now: Instant) -> (&Pixmap, Option<Rect>) {
        let (w, h) = (scene.width, scene.height);
        if self.frame.width != w || self.frame.height != h {
            self.frame = Pixmap::new(w, h);
            self.frame_valid = false;
        }
        let mut frame = std::mem::replace(&mut self.frame, Pixmap::new(0, 0));
        let valid = self.frame_valid;
        let damage = compose_into(scene, now, self, &mut frame, valid);
        self.frame = frame;
        self.frame_valid = scene.transition.is_none();
        let full = Rect { x: 0, y: 0, w, h };
        let rect = match damage {
            Damage::None => None,
            Damage::Region(r) => Some(r),
            Damage::Full => (!full.is_empty()).then_some(full),
        };
        (&self.frame, rect)
    }

    /// 直近の `compose` の結果。
    pub fn frame(&self) -> &Pixmap {
        &self.frame
    }
}

fn ensure_surface(buf: &mut Pixmap, w: u32, h: u32) {
    if buf.width != w || buf.height != h {
        *buf = Pixmap::new(w, h);
    }
}

/// ページ内容が時刻依存（リベール進行中/quake 中）かどうか。
/// 時刻依存ならページ合成をキャッシュできない。
fn pages_time_dependent(scene: &Scene, now: Instant) -> bool {
    if scene.is_quake_active(now) {
        return true;
    }
    scene.fore.values().chain(scene.back.values()).any(|l| {
        l.reveal_active(now)
            || l.tween.as_ref().is_some_and(|t| !t.is_finished(now))
            || l.crop_tween.as_ref().is_some_and(|t| !t.is_finished(now))
    })
}

/// レイヤの実効 x/y/opacity。tween 進行中はその時点の補間値、それ以外は基本値。
fn effective_transform(layer: &Layer, now: Instant) -> (i32, i32, u8) {
    match &layer.tween {
        Some(t) => (t.current_x(now), t.current_y(now), t.current_opacity(now)),
        None => (layer.x, layer.y, layer.opacity),
    }
}

/// シーンを out へ合成する（`out` の前の中身は使わない）。
pub fn compose_frame(scene: &Scene, now: Instant, bufs: &mut ComposeBufs, out: &mut Pixmap) {
    compose_into(scene, now, bufs, out, false);
    bufs.frame_valid = false;
}

/// `out_valid` は `out` が `bufs.prefix.prev` の合成結果をそのまま保持していること。
fn compose_into(
    scene: &Scene,
    now: Instant,
    bufs: &mut ComposeBufs,
    out: &mut Pixmap,
    out_valid: bool,
) -> Damage {
    let quake = quake_offset(scene, now);

    match &scene.transition {
        Some(trans) => {
            bufs.prefix.len = 0;
            ensure_surface(&mut bufs.fore, out.width, out.height);
            ensure_surface(&mut bufs.back, out.width, out.height);
            let cacheable = !pages_time_dependent(scene, now);
            if !cacheable || bufs.cached_revision != Some(scene.revision) {
                compose_page(&scene.fore, now, quake, &mut bufs.fore);
                compose_page(&scene.back, now, quake, &mut bufs.back);
                bufs.cached_revision = if cacheable {
                    Some(scene.revision)
                } else {
                    None
                };
            }
            let t = trans.progress(now);
            match &trans.method {
                TransMethod::Crossfade => out.lerp_from(&bufs.fore, &bufs.back, t),
                TransMethod::Universal { rule, vague } => {
                    out.universal_from(&bufs.fore, &bufs.back, rule, t, *vague)
                }
                TransMethod::Scroll { from } => out.scroll_from(&bufs.fore, &bufs.back, *from, t),
            }
            Damage::Full
        }
        None => {
            bufs.cached_revision = None;
            if !bufs.back.data.is_empty() {
                bufs.back = Pixmap::new(0, 0);
            }
            compose_page_cached(
                &scene.fore,
                now,
                quake,
                out,
                out_valid,
                &mut bufs.prefix,
                &mut bufs.fore,
            )
        }
    }
}

fn quake_offset(scene: &Scene, now: Instant) -> (i32, i32) {
    let Some(&(ax, ay, start, ms)) = scene.quake.as_deref() else {
        return (0, 0);
    };
    let elapsed_ms = now.duration_since(start).as_millis();
    if elapsed_ms >= ms as u128 {
        return (0, 0);
    }
    let elapsed = elapsed_ms as u32;
    // 減衰付きの擬似ランダム揺れ（決定的）
    let t = elapsed as f32 / 1000.0;
    let decay = 1.0 - (elapsed as f32 / ms as f32);
    let dx = (t * 73.0).sin() * ax as f32 * decay;
    let dy = (t * 97.0).cos() * ay as f32 * decay;
    (dx as i32, dy as i32)
}

fn compose_page(layers: &LayerMap, now: Instant, offset: (i32, i32), out: &mut Pixmap) {
    out.fill([0, 0, 0, 255]);
    let mut sorted: Vec<(&u32, &Layer)> = layers.iter().filter(|(_, l)| l.visible).collect();
    sorted.sort_by_key(|(id, l)| (l.z, **id));
    for (_, layer) in sorted {
        draw_layer(out, layer, now, offset);
    }
}

fn draw_layer(out: &mut Pixmap, layer: &Layer, now: Instant, offset: (i32, i32)) {
    let all = Rect {
        x: 0,
        y: 0,
        w: out.width,
        h: out.height,
    };
    draw_layer_within(out, layer, now, offset, all);
}

fn draw_layer_within(
    out: &mut Pixmap,
    layer: &Layer,
    now: Instant,
    offset: (i32, i32),
    clip: Rect,
) {
    let (ex, ey, eo) = effective_transform(layer, now);
    let lx = ex + offset.0;
    let ly = ey + offset.1;
    if let Some(pixmap) = &layer.pixmap {
        out.blit_over_within(pixmap, lx, ly, eo, layer.effective_crop(now), clip);
    }
    if let Some(text) = &layer.text {
        let total = text.raster.glyphs.len();
        let visible = text.reveal.visible_glyphs(total, now);
        for g in text.raster.glyphs.iter().take(visible) {
            out.blit_over_within(
                &g.pixmap,
                lx + text.raster.margin_x + g.x,
                ly + text.raster.margin_y + g.y,
                eo,
                None,
                clip,
            );
        }
    }
}

/// `compose_page` と同じ結果を、変わっていない下層を再利用して描く（`PrefixCache` 参照）。
/// `out_valid` なら前回からの変化だけを描き直す（`damage_between`）。
fn compose_page_cached(
    layers: &LayerMap,
    now: Instant,
    offset: (i32, i32),
    out: &mut Pixmap,
    out_valid: bool,
    cache: &mut PrefixCache,
    checkpoint: &mut Pixmap,
) -> Damage {
    cache.order.clear();
    for (&id, l) in layers {
        if l.visible {
            cache.order.push((l.z, id));
        }
    }
    cache.order.sort_unstable();

    cache.cur.clear();
    for &(_, id) in &cache.order {
        let l = &layers[&id];
        cache.cur.push(LayerSig::of(id, l, now, offset));
    }

    let same_size = checkpoint.width == out.width && checkpoint.height == out.height;
    let common = if cache.prev_offset == offset {
        cache
            .cur
            .iter()
            .zip(cache.prev.iter())
            .take_while(|(a, b)| a.same(b))
            .count()
    } else {
        0
    };
    if out_valid && cache.prev_offset == offset {
        let damage = damage_between(&cache.prev, &cache.cur, out.width, out.height);
        let partial = match damage {
            Damage::None => true,
            // 矩形が大きいと、全レイヤを描き直すよりチェックポイントの複写 + 上層だけの方が速い。
            Damage::Region(r) => {
                (r.w as u64 * r.h as u64) * 2 <= out.width as u64 * out.height as u64
            }
            Damage::Full => false,
        };
        if partial {
            if let Damage::Region(r) = damage {
                out.fill_rect(r, [0, 0, 0, 255]);
                for &(_, id) in &cache.order {
                    draw_layer_within(out, &layers[&id], now, offset, r);
                }
            }
            if cache.len > common {
                cache.len = 0;
            }
            std::mem::swap(&mut cache.prev, &mut cache.cur);
            return damage;
        }
    }
    let start = if same_size && cache.len > 0 && cache.len <= common {
        out.data.copy_from_slice(&checkpoint.data);
        cache.len
    } else {
        out.fill([0, 0, 0, 255]);
        0
    };
    let mut saved = start == common && start > 0;
    for (i, &(_, id)) in cache.order.iter().enumerate().skip(start) {
        if i == common && common > 0 {
            ensure_surface(checkpoint, out.width, out.height);
            checkpoint.data.copy_from_slice(&out.data);
            cache.len = common;
            saved = true;
        }
        draw_layer(out, &layers[&id], now, offset);
    }
    if !saved && common >= cache.order.len() && common > 0 {
        ensure_surface(checkpoint, out.width, out.height);
        checkpoint.data.copy_from_slice(&out.data);
        cache.len = common;
        saved = true;
    }
    if !saved {
        cache.len = 0;
    }
    std::mem::swap(&mut cache.prev, &mut cache.cur);
    cache.prev_offset = offset;
    Damage::Full
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scene::{LayerKind, Page, Scene};
    use crate::transition::{TransMethod, Transition};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    fn solid(w: u32, h: u32, rgba: [u8; 4]) -> Arc<Pixmap> {
        let mut p = Pixmap::new(w, h);
        p.fill(rgba);
        Arc::new(p)
    }

    fn px(out: &Pixmap, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * out.width + x) * 4) as usize;
        [
            out.data[i],
            out.data[i + 1],
            out.data[i + 2],
            out.data[i + 3],
        ]
    }

    /// 下層の合成を再利用する描画（`PrefixCache`）は、毎回ゼロから描いた結果と常に画素単位で一致する。
    /// 中間の層の変更・最上位への追加・下位の絵の差し替え・削除・非表示・見える幅の変更を順に行って確かめる。
    #[test]
    fn prefix_cache_matches_a_fresh_compose_after_every_kind_of_change() {
        let (w, h) = (24u32, 16u32);
        let mut scene = Scene::new(w, h);
        let ids: Vec<u32> = (0..6)
            .map(|_| scene.alloc_layer(LayerKind::Image))
            .collect();
        for (k, id) in ids.iter().enumerate() {
            let l = scene.layer_mut(Page::Fore, *id).unwrap();
            l.pixmap = Some(solid(
                10 + k as u32,
                8,
                [40 * k as u8, 200 - 20 * k as u8, 90, 128 + 20 * k as u8],
            ));
            l.x = 2 * k as i32;
            l.y = k as i32;
            l.z = k as i32;
            l.visible = true;
        }
        let mut cached = ComposeBufs::new(w, h);
        let mut out = Pixmap::new(w, h);
        let now = Instant::now();
        let mut check = |scene: &Scene, what: &str| {
            compose_frame(scene, now, &mut cached, &mut out);
            let mut fresh = ComposeBufs::new(w, h);
            let mut want = Pixmap::new(w, h);
            compose_frame(scene, now, &mut fresh, &mut want);
            assert_eq!(out.data, want.data, "{what}");
        };
        check(&scene, "初回");
        check(&scene, "変更なし（チェックポイントの再利用）");
        scene.layer_mut(Page::Fore, ids[3]).unwrap().opacity = 100;
        check(&scene, "中間の層の不透明度");
        scene.layer_mut(Page::Fore, ids[5]).unwrap().x = 9;
        check(&scene, "最上位の移動");
        check(&scene, "変更なし");
        scene.layer_mut(Page::Fore, ids[1]).unwrap().pixmap =
            Some(solid(12, 9, [250, 10, 10, 255]));
        check(&scene, "下位の絵の差し替え");
        let extra = scene.alloc_layer(LayerKind::Image);
        {
            let l = scene.layer_mut(Page::Fore, extra).unwrap();
            l.pixmap = Some(solid(6, 6, [1, 2, 3, 200]));
            l.z = 50;
            l.visible = true;
        }
        check(&scene, "最上位へ追加");
        scene.layer_mut(Page::Fore, ids[2]).unwrap().visible = false;
        check(&scene, "中間を非表示");
        scene.layer_mut(Page::Fore, ids[4]).unwrap().crop_w = Some(5);
        check(&scene, "見える幅");
        scene.layer_mut(Page::Fore, extra).unwrap().visible = false;
        check(&scene, "最上位を消す");
        scene.layer_mut(Page::Fore, ids[0]).unwrap().z = 7;
        check(&scene, "z の入れ替え");
        check(&scene, "最後に変更なし");
    }

    fn noise_pixmap(rng: &mut crate::test_support::Lcg, w: u32, h: u32) -> Arc<Pixmap> {
        let rgba: Vec<u8> = (0..w * h)
            .flat_map(|_| {
                // 完全透明（ゼロ）の画素も混ぜる。
                let a = [0u8, 255, 128, 37][rng.below(4)];
                [
                    rng.below(256) as u8,
                    rng.below(256) as u8,
                    rng.below(256) as u8,
                    a,
                ]
            })
            .collect();
        Arc::new(Pixmap::from_rgba_straight(w, h, &rgba))
    }

    fn random_raster(
        rng: &mut crate::test_support::Lcg,
        glyphs: &[Arc<Pixmap>],
        keep: &[crate::text::GlyphRaster],
        n: usize,
    ) -> Arc<RasterText> {
        let mut out = keep.to_vec();
        for i in out.len()..n {
            out.push(crate::text::GlyphRaster {
                x: (i % 8) as i32 * 5,
                y: (i / 8) as i32 * 6,
                pixmap: glyphs[rng.below(glyphs.len())].clone(),
                byte_start: i,
                byte_end: i + 1,
                line_i: i / 8,
            });
        }
        Arc::new(RasterText {
            glyphs: out,
            margin_x: 2,
            margin_y: 1,
        })
    }

    /// `ComposeBufs::compose` の差分描画は、毎フレームを新しいバッファで全面合成した結果と常に画素単位で一致し、
    /// 前回から変わった画素はすべて返した矩形の内側にある（None なら 1 画素も変わっていない）。移動・不透明度・
    /// 絵の差し替え・見える幅・表示切替・z・文字送り・追記・tween・quake・トランジションを無作為に混ぜて確かめる。
    #[test]
    fn incremental_compose_matches_fresh_compose_and_damage_covers_every_change() {
        use crate::scene::{CropTween, Tween};
        use crate::scene::{TextContent, TextReveal};

        let (w, h) = (64u32, 40u32);
        let mut rng = crate::test_support::Lcg(0x00DA_4A6E);
        let pics: Vec<Arc<Pixmap>> = [(64, 40), (20, 12), (9, 30), (33, 7), (5, 5), (70, 3)]
            .iter()
            .map(|&(pw, ph)| noise_pixmap(&mut rng, pw, ph))
            .collect();
        let glyph_pics: Vec<Arc<Pixmap>> = (0..3).map(|_| noise_pixmap(&mut rng, 4, 5)).collect();

        let mut scene = Scene::new(w, h);
        let ids: Vec<u32> = (0..5)
            .map(|_| scene.alloc_layer(LayerKind::Image))
            .collect();
        let text_id = scene.alloc_layer(LayerKind::Text);
        let t0 = Instant::now();
        for (k, &id) in ids.iter().enumerate() {
            let l = scene.layer_mut(Page::Fore, id).unwrap();
            l.pixmap = Some(pics[k].clone());
            l.z = k as i32;
            l.visible = true;
        }
        {
            let l = scene.layer_mut(Page::Fore, text_id).unwrap();
            l.pixmap = Some(pics[1].clone());
            l.x = 6;
            l.y = 20;
            l.z = 10;
            l.visible = true;
            l.text = Some(Box::new(TextContent {
                raster: random_raster(&mut rng, &glyph_pics, &[], 12),
                reveal: TextReveal {
                    from_glyph: 0,
                    start: Some(t0),
                    cps: 40.0,
                },
            }));
        }

        let mut bufs = ComposeBufs::new(w, h);
        let mut prev: Option<Pixmap> = None;
        let (mut partial, mut unchanged) = (0, 0);
        let mut now = t0;
        for step in 0..3000 {
            for _ in 0..rng.below(3) {
                let all: Vec<u32> = ids.iter().copied().chain([text_id]).collect();
                let id = all[rng.below(all.len())];
                let l = scene.layer_mut(Page::Fore, id).unwrap();
                match rng.below(14) {
                    0 => l.x = rng.below(90) as i32 - 20,
                    1 => l.y = rng.below(60) as i32 - 15,
                    2 => l.opacity = [0, 255, 128, 200][rng.below(4)],
                    3 => l.pixmap = Some(pics[rng.below(pics.len())].clone()),
                    4 => l.visible = !l.visible,
                    5 => l.z = rng.below(12) as i32,
                    6 => l.crop_w = [None, Some(0), Some(3), Some(17)][rng.below(4)],
                    7 => {
                        l.tween = Some(Box::new(Tween {
                            from_x: l.x,
                            from_y: l.y,
                            from_opacity: l.opacity,
                            to_x: rng.below(64) as i32,
                            to_y: rng.below(40) as i32,
                            to_opacity: rng.below(256) as u8,
                            start: now,
                            duration: Duration::from_millis(rng.below(200) as u64),
                            accel: 0.0,
                            spline: None,
                        }))
                    }
                    8 => l.tween = None,
                    9 => {
                        l.crop_tween = Some(Box::new(CropTween {
                            from: 0,
                            to: 40,
                            start: now,
                            duration: Duration::from_millis(150),
                            accel: 0.0,
                        }))
                    }
                    10 => {
                        if let Some(t) = l.text.as_mut() {
                            // 追記: 既存グリフはそのまま（同じ位置・同じ絵）で後ろに足す。
                            let keep = t.raster.glyphs.clone();
                            let n = keep.len() + 1 + rng.below(6);
                            t.raster = random_raster(&mut rng, &glyph_pics, &keep, n);
                            t.reveal.from_glyph = keep.len();
                            t.reveal.start = Some(now);
                        }
                    }
                    11 => {
                        if let Some(t) = l.text.as_mut() {
                            let n = rng.below(30);
                            t.raster = random_raster(&mut rng, &glyph_pics, &[], n);
                            t.reveal = TextReveal {
                                from_glyph: 0,
                                start: Some(now),
                                cps: 60.0,
                            };
                        }
                    }
                    12 => {
                        scene.quake = (rng.below(3) == 0)
                            .then(|| Box::new((3, 2, now, rng.below(120) as u32)));
                    }
                    _ => {
                        scene.transition = match scene.transition {
                            Some(_) => None,
                            None => Some(Box::new(Transition {
                                method: TransMethod::Crossfade,
                                start: now,
                                duration: Duration::from_millis(80),
                                skip: false,
                            })),
                        };
                    }
                }
            }
            // ops は変更のたびに revision を進める（トランジション中のページキャッシュはこれを見る）。
            scene.revision += 1;
            now += Duration::from_millis(rng.below(30) as u64);

            let (frame, damage) = bufs.compose(&scene, now);
            let frame = frame.clone();
            let mut want = Pixmap::new(w, h);
            compose_frame(&scene, now, &mut ComposeBufs::new(w, h), &mut want);
            if let Some(i) = frame.data.iter().zip(&want.data).position(|(a, b)| a != b) {
                let (x, y) = ((i / 4) as u32 % w, (i / 4) as u32 / w);
                panic!("step {step}: ({x},{y}) が全面合成と不一致");
            }
            if let Some(before) = &prev {
                match damage {
                    None => {
                        unchanged += 1;
                        assert_eq!(frame.data, before.data, "step {step}: None なのに変化");
                    }
                    Some(r) => {
                        if (r.w, r.h) != (w, h) {
                            partial += 1;
                        }
                        for y in 0..h {
                            for x in 0..w {
                                let inside = x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h;
                                if !inside {
                                    assert_eq!(
                                        px(&frame, x, y),
                                        px(before, x, y),
                                        "step {step}: 矩形 {r:?} の外の ({x},{y}) が変化"
                                    );
                                }
                            }
                        }
                    }
                }
            }
            prev = Some(frame);
        }
        assert!(
            partial > 300 && unchanged > 100,
            "partial={partial} unchanged={unchanged}"
        );
    }

    #[test]
    fn z_order_and_visibility() {
        let mut scene = Scene::new(4, 4);
        let bg = scene.alloc_layer(LayerKind::Image);
        let fg = scene.alloc_layer(LayerKind::Image);
        let hidden = scene.alloc_layer(LayerKind::Image);
        {
            let l = scene.layer_mut(Page::Fore, bg).unwrap();
            l.pixmap = Some(solid(4, 4, [255, 0, 0, 255]));
            l.z = 0;
            l.visible = true;
        }
        {
            let l = scene.layer_mut(Page::Fore, fg).unwrap();
            l.pixmap = Some(solid(2, 2, [0, 255, 0, 255]));
            l.z = 10;
            l.visible = true;
        }
        {
            let l = scene.layer_mut(Page::Fore, hidden).unwrap();
            l.pixmap = Some(solid(4, 4, [0, 0, 255, 255]));
            l.z = 20;
            l.visible = false;
        }
        let mut bufs = ComposeBufs::new(4, 4);
        let mut out = Pixmap::new(4, 4);
        compose_frame(&scene, Instant::now(), &mut bufs, &mut out);
        assert_eq!(px(&out, 0, 0), [0, 255, 0, 255]); // 前面の緑
        assert_eq!(px(&out, 3, 3), [255, 0, 0, 255]); // 背景の赤
    }

    #[test]
    fn crossfade_midpoint() {
        let mut scene = Scene::new(2, 2);
        let id = scene.alloc_layer(LayerKind::Image);
        {
            let l = scene.layer_mut(Page::Fore, id).unwrap();
            l.pixmap = Some(solid(2, 2, [0, 0, 0, 255]));
            l.visible = true;
        }
        {
            let l = scene.layer_mut(Page::Back, id).unwrap();
            l.pixmap = Some(solid(2, 2, [255, 255, 255, 255]));
            l.visible = true;
        }
        let start = Instant::now();
        scene.transition = Some(Box::new(Transition {
            method: TransMethod::Crossfade,
            start,
            duration: Duration::from_millis(100),
            skip: false,
        }));
        let mut bufs = ComposeBufs::new(2, 2);
        let mut out = Pixmap::new(2, 2);
        compose_frame(
            &scene,
            start + Duration::from_millis(50),
            &mut bufs,
            &mut out,
        );
        let p = px(&out, 0, 0);
        assert!((p[0] as i32 - 127).abs() <= 2, "mid gray, got {:?}", p);
    }

    #[test]
    fn scroll_transition_midpoint_shows_new_page_entering_from_left() {
        use crate::pixmap::ScrollDir;

        let mut scene = Scene::new(4, 4);
        let id = scene.alloc_layer(LayerKind::Image);
        {
            let l = scene.layer_mut(Page::Fore, id).unwrap();
            l.pixmap = Some(solid(4, 4, [255, 0, 0, 255])); // 旧ページ = 赤
            l.visible = true;
        }
        {
            let l = scene.layer_mut(Page::Back, id).unwrap();
            l.pixmap = Some(solid(4, 4, [0, 0, 255, 255])); // 新ページ = 青
            l.visible = true;
        }
        let start = Instant::now();
        scene.transition = Some(Box::new(Transition {
            method: TransMethod::Scroll {
                from: ScrollDir::Left,
            },
            start,
            duration: Duration::from_millis(100),
            skip: false,
        }));
        let mut bufs = ComposeBufs::new(4, 4);
        let mut out = Pixmap::new(4, 4);
        compose_frame(
            &scene,
            start + Duration::from_millis(50),
            &mut bufs,
            &mut out,
        );
        // t=0.5: 新ページ(青)が左半分を覆い、右半分はまだ旧ページ(赤)のはず。
        assert_eq!(px(&out, 0, 0), [0, 0, 255, 255]);
        assert_eq!(px(&out, 3, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn tween_moves_and_fades_layer_mid_animation() {
        use crate::scene::Tween;

        let mut scene = Scene::new(4, 4);
        let id = scene.alloc_layer(LayerKind::Image);
        let start = Instant::now();
        {
            let l = scene.layer_mut(Page::Fore, id).unwrap();
            l.pixmap = Some(solid(1, 1, [255, 0, 0, 255]));
            l.x = 0;
            l.y = 0;
            l.opacity = 0;
            l.visible = true;
            l.tween = Some(Box::new(Tween {
                from_x: 0,
                from_y: 0,
                from_opacity: 0,
                to_x: 2,
                to_y: 0,
                to_opacity: 255,
                start,
                duration: Duration::from_millis(100),
                accel: 0.0,
                spline: None,
            }));
        }
        let mut bufs = ComposeBufs::new(4, 4);
        let mut out = Pixmap::new(4, 4);

        // 中間点: x=1 付近、opacity 半分程度に見える。
        compose_frame(
            &scene,
            start + Duration::from_millis(50),
            &mut bufs,
            &mut out,
        );
        let mid = px(&out, 1, 0);
        assert!(
            mid[0] > 60 && mid[0] < 200,
            "中間点の赤成分が半透明程度のはず, got {:?}",
            mid
        );

        // 完了後: to 値 (x=2, opacity=255) で不透明に描画される。
        compose_frame(
            &scene,
            start + Duration::from_millis(200),
            &mut bufs,
            &mut out,
        );
        assert_eq!(px(&out, 2, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn opacity_blend() {
        let mut scene = Scene::new(1, 1);
        let bg = scene.alloc_layer(LayerKind::Image);
        {
            let l = scene.layer_mut(Page::Fore, bg).unwrap();
            l.pixmap = Some(solid(1, 1, [0, 0, 255, 255]));
            l.visible = true;
        }
        let fg = scene.alloc_layer(LayerKind::Image);
        {
            let l = scene.layer_mut(Page::Fore, fg).unwrap();
            l.pixmap = Some(solid(1, 1, [255, 0, 0, 255]));
            l.z = 1;
            l.opacity = 128;
            l.visible = true;
        }
        let mut bufs = ComposeBufs::new(1, 1);
        let mut out = Pixmap::new(1, 1);
        compose_frame(&scene, Instant::now(), &mut bufs, &mut out);
        let p = px(&out, 0, 0);
        assert!((p[0] as i32 - 128).abs() <= 2);
        assert!((p[2] as i32 - 127).abs() <= 2);
    }

    #[test]
    fn expired_quake_allows_transition_page_caching() {
        let mut scene = Scene::new(4, 4);
        let id = scene.alloc_layer(LayerKind::Image);
        {
            let l = scene.layer_mut(Page::Fore, id).unwrap();
            l.pixmap = Some(solid(4, 4, [255, 0, 0, 255]));
            l.visible = true;
        }
        {
            let l = scene.layer_mut(Page::Back, id).unwrap();
            l.pixmap = Some(solid(4, 4, [0, 0, 255, 255]));
            l.visible = true;
        }
        let start = Instant::now();
        scene.quake = Some(Box::new((8, 8, start, 100)));
        scene.transition = Some(Box::new(Transition {
            method: TransMethod::Crossfade,
            start,
            duration: Duration::from_millis(500),
            skip: false,
        }));

        let mut bufs = ComposeBufs::new(4, 4);
        let mut out = Pixmap::new(4, 4);

        // While quake is active, page synthesis cannot be cached.
        let during_quake = start + Duration::from_millis(50);
        assert!(pages_time_dependent(&scene, during_quake));
        compose_frame(&scene, during_quake, &mut bufs, &mut out);
        assert_eq!(bufs.cached_revision, None);

        // Once quake expires (even before settle_finished_tweens clears it), caching resumes.
        let after_quake = start + Duration::from_millis(200);
        assert!(!pages_time_dependent(&scene, after_quake));
        compose_frame(&scene, after_quake, &mut bufs, &mut out);
        assert_eq!(bufs.cached_revision, Some(scene.revision));

        // Second frame during the same transition reuses cached_revision.
        compose_frame(
            &scene,
            start + Duration::from_millis(250),
            &mut bufs,
            &mut out,
        );
        assert_eq!(bufs.cached_revision, Some(scene.revision));
    }
}

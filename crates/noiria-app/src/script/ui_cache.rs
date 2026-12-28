//! デコード済み画像・UI 描画結果のキャッシュ（通常画像・パネル・サムネイル・縮小画像）。
//! 同じ背景・立ち絵・パネルを毎回ディスク読込・PNG 復号・再描画しないためのもの。値は
//! `Arc<Pixmap>` なので、ヒットしたレイヤは画素を複製せず共有する（レイヤ側も `Arc<Pixmap>` を持つ）。
//!
//! 上限: 各キャッシュはバイト数で上限を持ち、その合計が総予算（既定 184 MiB、環境変数
//! `NOIRIA_CACHE_MB` で MiB 単位に変更でき、各上限は既定の比率のまま伸縮する）になる。
//!
//! 無効化: 通常画像・縮小画像はゲーム資産が実行中に変わらない前提でパス等を鍵にする。
//! パネルは「仕様の数値列そのもの」が鍵なので古くならない。サムネイルは鍵にファイルの
//! 更新時刻と長さを含め、`thumb_save` / `save_delete` では明示的にスロットごと捨てる（同一
//! タイムスタンプ内の上書きでも古い絵を出さない）。

use std::borrow::Borrow;
use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use noiria_core::assets::GameDir;
use noiria_core::pixmap::{Pixmap, checked_dims};
use noiria_core::savedata;

use crate::bridge::LockExt;

/// ゲーム資産の画像を読み、デコード後の寸法を `checked_dims` で検査して返す
/// （巨大な寸法の画像でレイヤ・縮小・合成が確保に失敗して abort するのを防ぐ）。
pub(crate) fn load_image_checked(game_dir: &GameDir, path: &str) -> Result<Pixmap, String> {
    let pixmap = game_dir.load_image(path).map_err(|e| e.to_string())?;
    checked_dims(pixmap.width, pixmap.height).map_err(|e| format!("{path}: {e}"))?;
    Ok(pixmap)
}

/// バイト上限付き LRU に載せる値のトレイト。
pub(crate) trait ByteSized {
    /// 占有バイト数。
    fn byte_size(&self) -> usize;
    /// キャッシュの外（表示中のレイヤなど）からも参照されているか。
    fn in_use(&self) -> bool;
}

impl ByteSized for Arc<Pixmap> {
    fn byte_size(&self) -> usize {
        self.data.len()
    }

    fn in_use(&self) -> bool {
        Arc::strong_count(self) > 1
    }
}

impl ByteSized for Arc<Vec<u8>> {
    fn byte_size(&self) -> usize {
        self.len()
    }

    fn in_use(&self) -> bool {
        Arc::strong_count(self) > 1
    }
}

/// 総バイト数で上限を持つ汎用 LRU（エントリ数は数十個なので、追い出しは最古の走査で足りる）。
///
/// 上限にはキャッシュの外からも参照中の値も数えるが、それらは追い出さない。追い出してもメモリは
/// 減らず、表示中の画像を次に要求されたときに再デコードして同じ画素を二重に持つことになるため。
/// 参照中の値だけで上限を超えている間は、上限を超えたまま保持する。
pub(crate) struct ByteLru<K: Eq + Hash + Clone, V: Clone + ByteSized> {
    map: HashMap<K, (V, u64)>,
    bytes: usize,
    cap_bytes: usize,
    tick: u64,
}

impl<K: Eq + Hash + Clone, V: Clone + ByteSized> ByteLru<K, V> {
    pub(crate) fn new(cap_bytes: usize) -> Self {
        Self {
            map: HashMap::new(),
            bytes: 0,
            cap_bytes,
            tick: 0,
        }
    }

    pub(crate) fn get<Q>(&mut self, k: &Q) -> Option<V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ?Sized,
    {
        self.tick += 1;
        let tick = self.tick;
        self.map.get_mut(k).map(|(v, t)| {
            *t = tick;
            v.clone()
        })
    }

    pub(crate) fn insert(&mut self, k: K, v: V) {
        let sz = v.byte_size();
        if let Some((old, _)) = self.map.remove(&k) {
            self.bytes -= old.byte_size();
        }
        if sz > self.cap_bytes {
            return;
        }
        self.tick += 1;
        self.map.insert(k, (v, self.tick));
        self.bytes += sz;
        while self.bytes > self.cap_bytes {
            let Some(oldest) = self
                .map
                .iter()
                .filter(|(_, (v, _))| !v.in_use())
                .min_by_key(|(_, (_, t))| *t)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some((p, _)) = self.map.remove(&oldest) {
                self.bytes -= p.byte_size();
            }
        }
    }

    pub(crate) fn remove_where(&mut self, f: impl Fn(&K) -> bool) {
        let doomed: Vec<K> = self.map.keys().filter(|k| f(k)).cloned().collect();
        for k in doomed {
            if let Some((p, _)) = self.map.remove(&k) {
                self.bytes -= p.byte_size();
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.map.len()
    }

    #[cfg(test)]
    pub(crate) fn bytes(&self) -> usize {
        self.bytes
    }
}

pub(crate) type PixmapLru<K> = ByteLru<K, Arc<Pixmap>>;
pub(crate) type RuleLru = ByteLru<SizedPathKey, Arc<Vec<u8>>>;

/// `layer.panel` の数値列（`PanelSpec::from_slice` が読む先頭 22 要素）をヒープ確保なしで鍵にする。
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(test, derive(Debug))]
pub(crate) struct PanelKey {
    len: u8,
    bits: [u64; 22],
}

pub(crate) fn panel_key(spec: &[f64]) -> PanelKey {
    let n = spec.len().min(22);
    let mut bits = [0u64; 22];
    for (dst, &v) in bits[..n].iter_mut().zip(spec) {
        *dst = v.to_bits();
    }
    PanelKey { len: n as u8, bits }
}

/// サムネイルの鍵: スロット名・表示寸法（0 = 規定寸法）・ファイルの更新時刻(ns)と長さ。
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct ThumbKey {
    pub(crate) mtime_ns: u128,
    pub(crate) slot: Box<str>,
    pub(crate) len: u64,
    pub(crate) w: u32,
    pub(crate) h: u32,
}

/// 縮小済み画像・ユニバーサルルール画像の共通キャッシュ鍵: パス・寸法。ゲーム資産は実行中に変わらない。
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct SizedPathKey {
    pub(crate) path: Box<str>,
    pub(crate) w: u32,
    pub(crate) h: u32,
}

const PANEL_CACHE_MAX_BYTES: usize = 64 << 20;
const THUMB_CACHE_MAX_BYTES: usize = 16 << 20;
const SCALED_CACHE_MAX_BYTES: usize = 24 << 20;
pub(crate) const IMAGE_CACHE_MAX_BYTES: usize = 64 << 20;
const RULE_CACHE_MAX_BYTES: usize = 16 << 20;

/// 画像系キャッシュの総予算の既定値（各キャッシュの既定上限の合計）。
pub(crate) const DEFAULT_CACHE_BUDGET: usize = PANEL_CACHE_MAX_BYTES
    + THUMB_CACHE_MAX_BYTES
    + SCALED_CACHE_MAX_BYTES
    + IMAGE_CACHE_MAX_BYTES
    + RULE_CACHE_MAX_BYTES;

/// `NOIRIA_CACHE_MB` の値（MiB 単位の正の整数）を総予算のバイト数にする。未設定・不正値は既定値。
fn parse_cache_budget_mb(v: Option<&str>) -> usize {
    v.and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|&mb| mb > 0)
        .map_or(DEFAULT_CACHE_BUDGET, |mb| mb.saturating_mul(1 << 20))
}

/// 画像の先読み依頼 1 回で受け付ける最大枚数と、デコード待ちとして溜められる最大枚数。
const MAX_IMAGES_PER_HINT: usize = 8;
const MAX_QUEUED_IMAGES: usize = 32;

pub(crate) struct UiCaches {
    pub(crate) panels: PixmapLru<PanelKey>,
    pub(crate) thumbs: PixmapLru<ThumbKey>,
    pub(crate) scaled: PixmapLru<SizedPathKey>,
    pub(crate) images: PixmapLru<Box<str>>,
    pub(crate) rules: RuleLru,
    /// 先読みワーカーが依頼を受けて待機中のパス（重複依頼の抑止用）。
    queued: HashSet<Box<str>>,
    /// 先読みワーカーがデコード中の画像パス。表示側は同じ画像を二重にデコードせず完了を待つ。
    decoding: HashSet<Box<str>>,
    decoded: Arc<Condvar>,
}

impl UiCaches {
    pub(crate) fn new() -> Self {
        Self::with_budget(parse_cache_budget_mb(
            std::env::var("NOIRIA_CACHE_MB").ok().as_deref(),
        ))
    }

    /// 総予算 `budget` バイトを各キャッシュへ既定の比率で配る。
    pub(crate) fn with_budget(budget: usize) -> Self {
        let cap = |default: usize| {
            (default as u128 * budget as u128 / DEFAULT_CACHE_BUDGET as u128)
                .try_into()
                .unwrap_or(usize::MAX)
        };
        Self {
            panels: PixmapLru::new(cap(PANEL_CACHE_MAX_BYTES)),
            thumbs: PixmapLru::new(cap(THUMB_CACHE_MAX_BYTES)),
            scaled: PixmapLru::new(cap(SCALED_CACHE_MAX_BYTES)),
            images: PixmapLru::new(cap(IMAGE_CACHE_MAX_BYTES)),
            rules: RuleLru::new(cap(RULE_CACHE_MAX_BYTES)),
            queued: HashSet::new(),
            decoding: HashSet::new(),
            decoded: Arc::new(Condvar::new()),
        }
    }

    pub(crate) fn forget_slot(&mut self, slot: &str) {
        self.thumbs.remove_where(|k| &*k.slot == slot);
    }

    /// 縮小画像のキャッシュに `w`x`h` の画像が何枚入るか。これを超えて先読みしても古いものを
    /// 追い出すだけ（かつ先読みのたびに再デコードになる）ので、先読みはこの枚数で打ち切る。
    pub(crate) fn scaled_capacity(&self, w: u32, h: u32) -> usize {
        let one = (w as usize)
            .saturating_mul(h as usize)
            .saturating_mul(4)
            .max(1);
        self.scaled.cap_bytes / one
    }
}

fn thumb_key(game_id: &str, slot: &str, w: u32, h: u32) -> Option<ThumbKey> {
    let meta = std::fs::metadata(savedata::thumb_path(game_id, slot).ok()?).ok()?;
    Some(ThumbKey {
        slot: slot.into(),
        w,
        h,
        mtime_ns: meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos()),
        len: meta.len(),
    })
}

/// セーブ領域のサムネイルを復号して返す（キャッシュにあればそれを共有）。w/h が 0 以外なら
/// ちょうどその寸法へ面積平均で拡縮、0 なら規定寸法に収める従来動作。無い/壊れていれば Err。
pub(crate) fn load_thumb_cached(
    cache: &Mutex<UiCaches>,
    game_id: &str,
    slot: &str,
    w: u32,
    h: u32,
) -> Result<Arc<Pixmap>, String> {
    let sized = w != 0 && h != 0;
    let key = thumb_key(game_id, slot, w, h);
    if let Some(p) = key
        .as_ref()
        .and_then(|k| cache.lock_unpoisoned().thumbs.get(k))
    {
        return Ok(p);
    }
    let (max_w, max_h) = if sized {
        (4096, 4096)
    } else {
        (savedata::THUMB_W, savedata::THUMB_H)
    };
    let mut pixmap = savedata::read_thumb(game_id, slot, max_w, max_h)
        .map_err(|e| format!("{e:#}"))?
        .ok_or_else(|| format!("サムネイルがありません: {slot}"))?;
    if sized && (pixmap.width != w || pixmap.height != h) {
        checked_dims(w, h)?;
        pixmap = pixmap.resize_area(w, h);
    }
    let pixmap = Arc::new(pixmap);
    if let Some(k) = key {
        cache.lock_unpoisoned().thumbs.insert(k, pixmap.clone());
    }
    Ok(pixmap)
}

/// ゲーム資産の画像をデコードして返す（キャッシュにあれば `Arc<Pixmap>` を共有）。先読みワーカーが
/// 同じ画像をデコード中なら、二重にデコードせず完了を待つ（待つ長さは自分でデコードする場合以下）。
pub(crate) fn load_image_cached(
    cache: &Mutex<UiCaches>,
    game_dir: &GameDir,
    path: &str,
) -> Result<Arc<Pixmap>, String> {
    let mut guard = cache.lock_unpoisoned();
    loop {
        if let Some(p) = guard.images.get(path) {
            return Ok(p);
        }
        if !guard.decoding.contains(path) {
            break;
        }
        let decoded = guard.decoded.clone();
        guard = decoded
            .wait(guard)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    drop(guard);
    let pixmap = Arc::new(load_image_checked(game_dir, path)?);
    cache
        .lock_unpoisoned()
        .images
        .insert(path.into(), pixmap.clone());
    Ok(pixmap)
}

/// 先読みワーカーによるデコード中の印。drop で外して待機中の表示側を起こす（失敗・panic でも必ず外れる）。
struct DecodingMark<'a> {
    cache: &'a Mutex<UiCaches>,
    path: &'a str,
}

impl<'a> DecodingMark<'a> {
    /// すでにキャッシュにある・他でデコード中なら `None`。
    fn begin(cache: &'a Mutex<UiCaches>, path: &'a str) -> Option<Self> {
        let mut guard = cache.lock_unpoisoned();
        if guard.images.get(path).is_some() || !guard.decoding.insert(path.into()) {
            return None;
        }
        Some(Self { cache, path })
    }
}

impl Drop for DecodingMark<'_> {
    fn drop(&mut self) {
        let decoded = {
            let mut guard = self.cache.lock_unpoisoned();
            guard.decoding.remove(self.path);
            guard.decoded.clone()
        };
        decoded.notify_all();
    }
}

/// 先読みの 1 枚。デコードして `images` キャッシュへ入れ、入れたバイト数を返す（失敗・既出は 0）。
fn prefetch_image(cache: &Mutex<UiCaches>, game_dir: &GameDir, path: &str) -> usize {
    let Some(_mark) = DecodingMark::begin(cache, path) else {
        return 0;
    };
    let Ok(pixmap) = load_image_checked(game_dir, path) else {
        return 0;
    };
    let pixmap = Arc::new(pixmap);
    let bytes = pixmap.data.len();
    cache.lock_unpoisoned().images.insert(path.into(), pixmap);
    bytes
}

/// ゲーム資産の画像を w x h へ面積平均で縮めて返す（キャッシュにあればそれを共有）。
pub(crate) fn load_scaled_cached(
    cache: &Mutex<UiCaches>,
    game_dir: &GameDir,
    path: &str,
    w: u32,
    h: u32,
) -> Result<Arc<Pixmap>, String> {
    let key = SizedPathKey {
        path: path.into(),
        w,
        h,
    };
    let existing_full = {
        let mut guard = cache.lock_unpoisoned();
        if let Some(p) = guard.scaled.get(&key) {
            return Ok(p);
        }
        guard.images.get(path)
    };
    checked_dims(w, h)?;
    let pixmap = if let Some(full) = existing_full {
        if full.width == w && full.height == h {
            // `images` 側の `Arc` を `scaled` にも入れると、両キャッシュが互いを `in_use()` と見なして
            // どちらも追い出せなくなる（予算も二重計上になる）ため、そのまま返す。
            return Ok(full);
        }
        Arc::new(full.resize_area(w, h))
    } else {
        let decoded = load_image_checked(game_dir, path)?;
        let resized = if decoded.width == w && decoded.height == h {
            decoded
        } else {
            decoded.resize_area(w, h)
        };
        Arc::new(resized)
    };
    cache.lock_unpoisoned().scaled.insert(key, pixmap.clone());
    Ok(pixmap)
}

/// ユニバーサルトランジションのルール画像をスクリーン寸法の輝度プレーンとしてキャッシュする。
pub(crate) fn load_rule_cached(
    cache: &Mutex<UiCaches>,
    game_dir: &GameDir,
    path: &str,
    scene_w: u32,
    scene_h: u32,
) -> Result<Arc<Vec<u8>>, String> {
    let key = SizedPathKey {
        path: path.into(),
        w: scene_w,
        h: scene_h,
    };
    if let Some(plane) = cache.lock_unpoisoned().rules.get(&key) {
        return Ok(plane);
    }
    let (w, h, rgba) = game_dir.load_image_rgba(path).map_err(|e| e.to_string())?;
    checked_dims(w, h).map_err(|e| format!("{path}: {e}"))?;
    let plane = Arc::new(noiria_core::transition::rule_plane_from_rgba(
        w, h, &rgba, scene_w, scene_h,
    ));
    cache.lock_unpoisoned().rules.insert(key, plane.clone());
    Ok(plane)
}

enum Job {
    Images { paths: Vec<String> },
    Scaled { paths: Vec<String>, w: u32, h: u32 },
    Thumbs { w: u32, h: u32 },
}

struct Worker {
    tx: Sender<Job>,
    handle: JoinHandle<()>,
}

/// サムネイル・縮小画像の先読みを 1 本のワーカースレッドとキューで行う（以前は呼び出しごとに
/// デタッチスレッドを作っていたので、メニューを開閉するたびにスレッドが積み上がり、終了時にも
/// 止められなかった）。ワーカーは最初の依頼で起動し、drop で停止（実行中の 1 枚が終わるまで待って join）。
pub(crate) struct Prefetcher {
    cache: Arc<Mutex<UiCaches>>,
    game_dir: GameDir,
    game_id: String,
    stop: Arc<AtomicBool>,
    worker: Mutex<Option<Worker>>,
    #[cfg(test)]
    spawned: std::sync::atomic::AtomicUsize,
}

impl Prefetcher {
    pub(crate) fn new(cache: Arc<Mutex<UiCaches>>, game_dir: GameDir, game_id: String) -> Self {
        Self {
            cache,
            game_dir,
            game_id,
            stop: Arc::new(AtomicBool::new(false)),
            worker: Mutex::new(None),
            #[cfg(test)]
            spawned: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    /// ゲーム資産の画像を w x h の縮小サムネイルにしておく。キャッシュに入りきらない枚数は先読みしない。
    pub(crate) fn scaled(&self, mut paths: Vec<String>, w: u32, h: u32) {
        let capacity = self.cache.lock_unpoisoned().scaled_capacity(w, h);
        paths.truncate(capacity);
        self.submit(Job::Scaled { paths, w, h });
    }

    /// 次に表示される画像（ゲーム資産の相対パス）を別スレッドでデコードして `images` キャッシュへ
    /// 入れておく。実表示の `load_image_cached` がほぼ待たずに当たる。キャッシュ済み・依頼済みのパスは
    /// 飛ばし、1 回の依頼・待機中の総数には上限を設ける（古いヒントで本来の読込を遅らせない）。
    pub(crate) fn images(&self, paths: Vec<String>) {
        let accepted: Vec<String> = {
            let mut guard = self.cache.lock_unpoisoned();
            let mut out = Vec::new();
            for p in paths {
                if out.len() >= MAX_IMAGES_PER_HINT || guard.queued.len() >= MAX_QUEUED_IMAGES {
                    break;
                }
                if p.is_empty()
                    || guard.images.get(p.as_str()).is_some()
                    || guard.decoding.contains(p.as_str())
                {
                    continue;
                }
                if guard.queued.insert(p.as_str().into()) {
                    out.push(p);
                }
            }
            out
        };
        if !accepted.is_empty()
            && !self.submit(Job::Images {
                paths: accepted.clone(),
            })
        {
            let mut guard = self.cache.lock_unpoisoned();
            for p in &accepted {
                guard.queued.remove(p.as_str());
            }
        }
    }

    /// 一覧に出るスロット（`auto` / `quick` / `saveN`）の PNG を先読みする。
    pub(crate) fn thumbs(&self, w: u32, h: u32) {
        self.submit(Job::Thumbs { w, h });
    }

    fn submit(&self, job: Job) -> bool {
        let mut guard = self.worker.lock_unpoisoned();
        if guard.is_none() {
            let (tx, rx) = channel::<Job>();
            let cache = self.cache.clone();
            let game_dir = self.game_dir.clone();
            let game_id = self.game_id.clone();
            let stop = self.stop.clone();
            let spawned = std::thread::Builder::new()
                .name("noiria-prefetch".into())
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            run_job(&cache, &game_dir, &game_id, &stop, job);
                        }));
                    }
                });
            let Ok(handle) = spawned else { return false };
            #[cfg(test)]
            self.spawned.fetch_add(1, Ordering::SeqCst);
            *guard = Some(Worker { tx, handle });
        }
        guard.as_ref().is_some_and(|w| w.tx.send(job).is_ok())
    }
}

impl Drop for Prefetcher {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(w) = self
            .worker
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            drop(w.tx);
            let _ = w.handle.join();
        }
    }
}

fn run_job(
    cache: &Mutex<UiCaches>,
    game_dir: &GameDir,
    game_id: &str,
    stop: &AtomicBool,
    job: Job,
) {
    match job {
        Job::Images { paths } => {
            let mut budget = cache.lock_unpoisoned().images.cap_bytes / 2;
            for p in paths {
                cache.lock_unpoisoned().queued.remove(p.as_str());
                if stop.load(Ordering::Relaxed) || budget == 0 {
                    continue;
                }
                budget = budget.saturating_sub(prefetch_image(cache, game_dir, &p));
            }
        }
        Job::Scaled { paths, w, h } => {
            for p in paths {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let _ = load_scaled_cached(cache, game_dir, &p, w, h);
            }
        }
        Job::Thumbs { w, h } => {
            let Ok(dir) = savedata::save_dir(game_id) else {
                return;
            };
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            let mut slots: Vec<String> = entries
                .flatten()
                .filter_map(|e| {
                    let p = e.path();
                    if p.extension().and_then(|x| x.to_str()) != Some("png") {
                        return None;
                    }
                    let stem = p.file_stem()?.to_str()?.to_string();
                    let numbered = stem
                        .strip_prefix("save")
                        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
                    (stem == "auto" || stem == "quick" || numbered).then_some(stem)
                })
                .collect();
            slots.sort();
            for slot in slots {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let _ = load_thumb_cached(cache, game_id, &slot, w, h);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn px(w: u32, h: u32) -> Arc<Pixmap> {
        Arc::new(Pixmap::new(w, h))
    }

    #[test]
    fn evicts_least_recently_used_over_the_byte_cap() {
        let mut c: PixmapLru<u32> = PixmapLru::new(3 * 16 * 4);
        c.insert(1, px(4, 4));
        c.insert(2, px(4, 4));
        c.insert(3, px(4, 4));
        assert_eq!(c.len(), 3);
        // 1 を触って最新にしてから 4 を入れると、最古の 2 が落ちる
        assert!(c.get(&1).is_some());
        c.insert(4, px(4, 4));
        assert_eq!(c.len(), 3);
        assert!(c.get(&2).is_none());
        assert!(c.get(&1).is_some() && c.get(&3).is_some() && c.get(&4).is_some());
    }

    #[test]
    fn oversized_entry_is_not_stored_and_replacing_keeps_the_byte_count() {
        let mut c: PixmapLru<u32> = PixmapLru::new(64);
        c.insert(1, px(100, 100));
        assert_eq!(c.len(), 0);
        c.insert(2, px(4, 4));
        c.insert(2, px(4, 4));
        c.insert(3, px(4, 4));
        c.insert(4, px(4, 4));
        assert_eq!(c.len(), 1, "64 バイト上限に 64 バイトのものは 1 つだけ入る");
    }

    #[test]
    fn forget_slot_drops_every_size_of_that_slot_only() {
        let mut c = UiCaches::new();
        let key = |slot: &str, w: u32| ThumbKey {
            slot: slot.into(),
            w,
            h: 10,
            mtime_ns: 1,
            len: 2,
        };
        c.thumbs.insert(key("save1", 336), px(2, 2));
        c.thumbs.insert(key("save1", 0), px(2, 2));
        c.thumbs.insert(key("save2", 336), px(2, 2));
        c.forget_slot("save1");
        assert!(c.thumbs.get(&key("save1", 336)).is_none());
        assert!(c.thumbs.get(&key("save1", 0)).is_none());
        assert!(c.thumbs.get(&key("save2", 336)).is_some());
    }

    fn prefetch_game(name: &str, images: usize) -> (GameDir, std::path::PathBuf) {
        let ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("noiria-{name}-{ns}"));
        std::fs::create_dir_all(dir.join("img")).unwrap();
        std::fs::write(
            dir.join("game.json"),
            format!(r#"{{"title":"t","id":"noiria-{name}","main":"main.ts"}}"#),
        )
        .unwrap();
        let mut p = Pixmap::new(8, 8);
        p.fill([10, 20, 30, 255]);
        for i in 0..images {
            noiria_core::assets::save_png(&p, &dir.join(format!("img/{i}.png"))).unwrap();
        }
        let (game_dir, _) = GameDir::open(&dir).unwrap();
        (game_dir, dir)
    }

    fn wait_until(limit: std::time::Duration, f: impl Fn() -> bool) -> bool {
        let t = std::time::Instant::now();
        while t.elapsed() < limit {
            if f() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        f()
    }

    /// 先読みの依頼は何度出しても 1 本のワーカーが順に処理する（以前は依頼ごとにデタッチスレッドを作った）。
    #[test]
    fn prefetch_requests_share_one_worker_and_fill_the_cache() {
        let (game_dir, dir) = prefetch_game("prefetch-one-worker", 3);
        let cache = Arc::new(Mutex::new(UiCaches::new()));
        let pf = Prefetcher::new(cache.clone(), game_dir, "noiria-prefetch-one-worker".into());
        let paths: Vec<String> = (0..3).map(|i| format!("img/{i}.png")).collect();
        for _ in 0..50 {
            pf.scaled(paths.clone(), 4, 4);
        }
        assert_eq!(pf.spawned.load(Ordering::SeqCst), 1);
        assert!(wait_until(std::time::Duration::from_secs(10), || {
            cache.lock_unpoisoned().scaled.len() == 3
        }));
        drop(pf);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// drop でワーカーが止まる（join される）。残りの先読みは捨てられ、それ以降キャッシュは増えない。
    #[test]
    fn dropping_the_prefetcher_stops_and_joins_the_worker() {
        let (game_dir, dir) = prefetch_game("prefetch-stop", 40);
        let cache = Arc::new(Mutex::new(UiCaches::new()));
        let pf = Prefetcher::new(cache.clone(), game_dir, "noiria-prefetch-stop".into());
        let paths: Vec<String> = (0..40).map(|i| format!("img/{i}.png")).collect();
        pf.scaled(paths, 4, 4);
        drop(pf);
        let after_drop = cache.lock_unpoisoned().scaled.len();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(
            cache.lock_unpoisoned().scaled.len(),
            after_drop,
            "drop 後も先読みが続いている"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    /// キャッシュに入りきらない枚数は先読みしない（入れた端から追い出し合って、毎回再デコードになるため）。
    #[test]
    fn scaled_prefetch_is_capped_to_what_the_cache_can_hold() {
        let caches = UiCaches::new();
        // 336x189x4 = 254,016 バイト。24MiB の上限には 98 枚入る。
        assert_eq!(
            caches.scaled_capacity(336, 189),
            (24 << 20) / (336 * 189 * 4)
        );
        assert!(caches.scaled_capacity(336, 189) >= 90);
    }

    #[test]
    fn panel_key_distinguishes_specs() {
        assert_eq!(panel_key(&[1.0, 2.0]), panel_key(&[1.0, 2.0]));
        assert_ne!(panel_key(&[1.0, 2.0]), panel_key(&[1.0, 2.5]));
    }

    #[test]
    fn load_image_cached_hits_cache_and_shares_arc() {
        let (game_dir, dir) = prefetch_game("image-cache-hit", 1);
        let cache = Mutex::new(UiCaches::new());

        let first = load_image_cached(&cache, &game_dir, "img/0.png").unwrap();
        std::fs::remove_file(dir.join("img/0.png")).unwrap();
        let second = load_image_cached(&cache, &game_dir, "img/0.png").unwrap();

        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(cache.lock_unpoisoned().images.len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn images_cache_evicts_least_recently_used_over_byte_cap() {
        let (game_dir, dir) = prefetch_game("image-cache-evict", 3);
        let mut ui = UiCaches::new();
        ui.images = PixmapLru::new(2 * 8 * 8 * 4);
        let cache = Mutex::new(ui);

        let a = load_image_cached(&cache, &game_dir, "img/0.png").unwrap();
        load_image_cached(&cache, &game_dir, "img/1.png").unwrap();
        let a2 = load_image_cached(&cache, &game_dir, "img/0.png").unwrap();
        assert!(Arc::ptr_eq(&a, &a2));

        let _c = load_image_cached(&cache, &game_dir, "img/2.png").unwrap();
        let mut guard = cache.lock_unpoisoned();
        assert_eq!(guard.images.len(), 2);
        assert_eq!(guard.images.bytes(), 2 * 8 * 8 * 4);
        assert!(guard.images.get("img/1.png").is_none());
        assert!(guard.images.get("img/0.png").is_some());
        assert!(guard.images.get("img/2.png").is_some());
        drop(guard);
        std::fs::remove_dir_all(&dir).ok();
    }
    /// 表示中（キャッシュ外からも参照中）の画像は上限を超えても追い出さず、再要求で同じ画素を
    /// 共有する。参照が無くなれば次の挿入で LRU として追い出される。
    #[test]
    fn values_still_in_use_are_kept_over_the_cap_and_evicted_once_released() {
        let mut c: PixmapLru<u32> = PixmapLru::new(2 * 16 * 4);
        let shown = px(4, 4);
        c.insert(1, shown.clone());
        c.insert(2, px(4, 4));
        c.insert(3, px(4, 4));
        assert!(c.get(&2).is_none(), "参照の無い最古の 2 が先に落ちる");
        let again = c.get(&1).expect("表示中の 1 は残る");
        assert!(Arc::ptr_eq(&shown, &again));
        drop(again);

        let held: Vec<_> = (10..13).map(|k| (k, px(4, 4))).collect();
        for (k, p) in &held {
            c.insert(*k, p.clone());
        }
        assert_eq!(c.len(), 4, "参照中の 1・10・11・12 は上限を超えても残る");
        assert!(c.get(&3).is_none());
        assert_eq!(c.bytes(), 4 * 16 * 4);

        drop(held);
        drop(shown);
        c.insert(20, px(4, 4));
        assert_eq!(c.bytes(), 2 * 16 * 4, "参照が無くなれば上限まで戻る");
        assert!(c.get(&20).is_some() && c.get(&12).is_some());
    }

    #[test]
    fn cache_budget_scales_every_cap_and_comes_from_noiria_cache_mb() {
        assert_eq!(parse_cache_budget_mb(None), DEFAULT_CACHE_BUDGET);
        assert_eq!(parse_cache_budget_mb(Some(" 512 ")), 512 << 20);
        for bad in ["0", "-1", "abc", ""] {
            assert_eq!(
                parse_cache_budget_mb(Some(bad)),
                DEFAULT_CACHE_BUDGET,
                "{bad:?}"
            );
        }
        let d = UiCaches::with_budget(DEFAULT_CACHE_BUDGET);
        assert_eq!(d.images.cap_bytes, IMAGE_CACHE_MAX_BYTES);
        assert_eq!(d.scaled.cap_bytes, SCALED_CACHE_MAX_BYTES);
        let half = UiCaches::with_budget(DEFAULT_CACHE_BUDGET / 2);
        let caps = |c: &UiCaches| {
            [
                c.panels.cap_bytes,
                c.thumbs.cap_bytes,
                c.scaled.cap_bytes,
                c.images.cap_bytes,
                c.rules.cap_bytes,
            ]
        };
        assert_eq!(caps(&half).map(|b| b * 2), caps(&d));
        assert_eq!(caps(&d).iter().sum::<usize>(), DEFAULT_CACHE_BUDGET);
    }

    #[test]
    fn load_scaled_at_native_size_does_not_pin_across_images_and_scaled_caches() {
        let (game_dir, dir) = prefetch_game("native-scaled-evict", 4);
        let one = 8 * 8 * 4;
        let mut ui = UiCaches::new();
        ui.images = PixmapLru::new(2 * one);
        ui.scaled = PixmapLru::new(one);
        let cache = Mutex::new(ui);

        let full = load_image_cached(&cache, &game_dir, "img/0.png").unwrap();
        let same = load_scaled_cached(&cache, &game_dir, "img/0.png", 8, 8).unwrap();
        assert!(Arc::ptr_eq(&full, &same));
        assert_eq!(cache.lock_unpoisoned().scaled.len(), 0);
        drop(same);
        drop(full);

        // 外部参照がすべて落ちたので、上限を超える新規挿入で `img/0.png` は追い出される。
        load_image_cached(&cache, &game_dir, "img/1.png").unwrap();
        load_image_cached(&cache, &game_dir, "img/2.png").unwrap();
        {
            let mut guard = cache.lock_unpoisoned();
            assert_eq!(guard.images.len(), 2);
            assert_eq!(guard.images.bytes(), 2 * one);
            assert!(guard.images.get("img/0.png").is_none());
            assert_eq!(guard.scaled.bytes(), 0);
        }

        // `images` に無い画像をネイティブ寸法で `load_scaled_cached` した場合も、`scaled` だけに
        // 入り外部参照を落とせば追い出される。
        load_scaled_cached(&cache, &game_dir, "img/3.png", 8, 8).unwrap();
        load_scaled_cached(&cache, &game_dir, "img/3.png", 4, 4).unwrap();
        {
            let mut guard = cache.lock_unpoisoned();
            assert!(guard.images.get("img/3.png").is_none());
            assert!(
                guard
                    .scaled
                    .get(&SizedPathKey {
                        path: "img/3.png".into(),
                        w: 8,
                        h: 8,
                    })
                    .is_none()
            );
            assert_eq!(guard.scaled.len(), 1);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    fn img_paths(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("img/{i}.png")).collect()
    }

    fn images_cached(cache: &Mutex<UiCaches>) -> usize {
        cache.lock_unpoisoned().images.len()
    }

    /// 先読みした画像は画像キャッシュに入り、元ファイルが消えても表示側の読込が共有 Arc で当たる。
    #[test]
    fn prefetched_images_are_cache_hits_for_the_real_load() {
        let (game_dir, dir) = prefetch_game("prefetch-images-hit", 3);
        let cache = Arc::new(Mutex::new(UiCaches::new()));
        let pf = Prefetcher::new(
            cache.clone(),
            game_dir.clone(),
            "noiria-prefetch-images-hit".into(),
        );
        pf.images(img_paths(3));
        assert!(wait_until(std::time::Duration::from_secs(10), || {
            images_cached(&cache) == 3
        }));
        for i in 0..3 {
            std::fs::remove_file(dir.join(format!("img/{i}.png"))).unwrap();
        }
        let first = load_image_cached(&cache, &game_dir, "img/1.png").unwrap();
        let second = load_image_cached(&cache, &game_dir, "img/1.png").unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!((first.width, first.height), (8, 8));
        assert_eq!(&first.data[..4], &[10, 20, 30, 255]);
        drop(pf);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 先読みの結果は、先読みなしで読んだ結果と画素まで同じ（表示結果を変えない）。
    #[test]
    fn prefetched_pixmap_equals_a_cold_decode() {
        let (game_dir, dir) = prefetch_game("prefetch-images-equal", 2);
        let cold = load_image_cached(&Mutex::new(UiCaches::new()), &game_dir, "img/0.png").unwrap();
        let cache = Arc::new(Mutex::new(UiCaches::new()));
        let pf = Prefetcher::new(
            cache.clone(),
            game_dir.clone(),
            "noiria-prefetch-images-equal".into(),
        );
        pf.images(img_paths(2));
        let warm = load_image_cached(&cache, &game_dir, "img/0.png").unwrap();
        assert_eq!(warm.data, cold.data);
        drop(pf);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 重複・空・キャッシュ済みのパスは依頼しない。1 回の依頼は上限枚数まで。
    #[test]
    fn image_hints_skip_duplicates_cached_paths_and_cap_the_batch() {
        let (game_dir, dir) = prefetch_game("prefetch-images-cap", 20);
        let cache = Arc::new(Mutex::new(UiCaches::new()));
        let pf = Prefetcher::new(
            cache.clone(),
            game_dir.clone(),
            "noiria-prefetch-images-cap".into(),
        );
        let mut hint = vec![
            String::new(),
            "img/0.png".to_string(),
            "img/0.png".to_string(),
        ];
        hint.extend(img_paths(20));
        pf.images(hint);
        assert!(wait_until(std::time::Duration::from_secs(10), || {
            images_cached(&cache) == MAX_IMAGES_PER_HINT
        }));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(images_cached(&cache), MAX_IMAGES_PER_HINT);
        drop(pf);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 先読みワーカーがデコード中の画像は、表示側が二重にデコードせず完了を待つ（待った結果が当たる）。
    #[test]
    fn real_load_waits_for_an_inflight_prefetch_instead_of_decoding_twice() {
        let (game_dir, dir) = prefetch_game("prefetch-images-wait", 1);
        let cache = Arc::new(Mutex::new(UiCaches::new()));
        let mark = DecodingMark::begin(&cache, "img/0.png").expect("先頭の印は取れる");
        assert!(DecodingMark::begin(&cache, "img/0.png").is_none());
        // 元ファイルを消しておく: 表示側が自分でデコードしようとすると失敗するので、待たなかった場合に検出できる。
        let pixmap = Arc::new(load_image_checked(&game_dir, "img/0.png").unwrap());
        std::fs::remove_file(dir.join("img/0.png")).unwrap();
        let waiter = {
            let (cache, game_dir) = (cache.clone(), game_dir.clone());
            std::thread::spawn(move || load_image_cached(&cache, &game_dir, "img/0.png"))
        };
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!waiter.is_finished(), "デコード中の間は待っているはず");
        cache
            .lock_unpoisoned()
            .images
            .insert("img/0.png".into(), pixmap.clone());
        drop(mark);
        let got = waiter.join().unwrap().unwrap();
        assert!(Arc::ptr_eq(&got, &pixmap));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 先読みが失敗（デコード不能）で終わっても待機中の表示側は起こされ、自分の読込で従来どおりエラーになる。
    #[test]
    fn failed_prefetch_wakes_the_waiter_which_then_reports_its_own_error() {
        let (game_dir, dir) = prefetch_game("prefetch-images-fail", 0);
        let cache = Arc::new(Mutex::new(UiCaches::new()));
        let mark = DecodingMark::begin(&cache, "img/missing.png").unwrap();
        let waiter = {
            let (cache, game_dir) = (cache.clone(), game_dir.clone());
            std::thread::spawn(move || load_image_cached(&cache, &game_dir, "img/missing.png"))
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(mark);
        assert!(waiter.join().unwrap().is_err());
        assert!(cache.lock_unpoisoned().decoding.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 存在しない・壊れた画像の先読みは黙って捨てる（キャッシュも待機印も残さない）。
    #[test]
    fn prefetching_a_missing_image_leaves_no_trace() {
        let (game_dir, dir) = prefetch_game("prefetch-images-missing", 1);
        std::fs::write(dir.join("img/bad.png"), b"not a png").unwrap();
        let cache = Arc::new(Mutex::new(UiCaches::new()));
        let pf = Prefetcher::new(
            cache.clone(),
            game_dir,
            "noiria-prefetch-images-missing".into(),
        );
        pf.images(vec![
            "img/none.png".into(),
            "img/bad.png".into(),
            "img/0.png".into(),
        ]);
        assert!(wait_until(std::time::Duration::from_secs(10), || {
            images_cached(&cache) == 1
        }));
        drop(pf);
        let guard = cache.lock_unpoisoned();
        assert!(guard.decoding.is_empty());
        assert!(guard.queued.is_empty());
        drop(guard);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// 画像の先読みを大量に積んだまま drop しても、ワーカーは止まって join され、以降キャッシュは増えない。
    #[test]
    fn dropping_with_image_hints_pending_stops_the_worker() {
        let (game_dir, dir) = prefetch_game("prefetch-images-drop", 40);
        let cache = Arc::new(Mutex::new(UiCaches::new()));
        let pf = Prefetcher::new(
            cache.clone(),
            game_dir,
            "noiria-prefetch-images-drop".into(),
        );
        for chunk in img_paths(40).chunks(MAX_IMAGES_PER_HINT) {
            pf.images(chunk.to_vec());
        }
        drop(pf);
        let after_drop = images_cached(&cache);
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(
            images_cached(&cache),
            after_drop,
            "drop 後も先読みが続いている"
        );
        assert!(cache.lock_unpoisoned().decoding.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `UiCaches::with_budget` で縮小された `images.cap_bytes` に従って先読み予算も縮小される。
    #[test]
    fn prefetch_images_respects_reduced_cache_budget() {
        let (game_dir, dir) = prefetch_game("prefetch-images-budget", 8);
        // 8x8 RGBA = 256B/枚。images.cap_bytes = 1024B（4 枚分）なので先読み予算はその半分の 512B（2 枚）。
        let total_budget = 1024 * DEFAULT_CACHE_BUDGET / IMAGE_CACHE_MAX_BYTES;
        let caches = UiCaches::with_budget(total_budget);
        assert_eq!(caches.images.cap_bytes, 1024);
        let cache = Arc::new(Mutex::new(caches));
        let pf = Prefetcher::new(
            cache.clone(),
            game_dir,
            "noiria-prefetch-images-budget".into(),
        );
        pf.images(img_paths(8));
        assert!(wait_until(std::time::Duration::from_secs(10), || {
            cache.lock_unpoisoned().queued.is_empty()
        }));
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert_eq!(images_cached(&cache), 2);
        drop(pf);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// ワーカー送信に失敗したとき、`images()` が `queued` に積んだパスを必ず解放する。
    #[test]
    fn prefetch_images_releases_queued_paths_when_submit_fails() {
        let (game_dir, dir) = prefetch_game("prefetch-images-submit-fail", 2);
        let cache = Arc::new(Mutex::new(UiCaches::new()));
        let pf = Prefetcher::new(
            cache.clone(),
            game_dir,
            "noiria-prefetch-images-submit-fail".into(),
        );
        let (tx, rx) = channel::<Job>();
        drop(rx);
        let handle = std::thread::spawn(|| {});
        *pf.worker.lock_unpoisoned() = Some(Worker { tx, handle });

        pf.images(img_paths(2));
        assert!(
            cache.lock_unpoisoned().queued.is_empty(),
            "submit 失敗時は queued から解放されるはず"
        );
        drop(pf);
        std::fs::remove_dir_all(&dir).ok();
    }
}

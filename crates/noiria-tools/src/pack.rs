//! ゲームディレクトリを暗号化 pak（既定 NPK2）にまとめる（`noiria-pack` CLI の実体）。
//! `noiria-export`（バイナリパッチ付き配布ビルド生成）からも同じロジックを使う。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, bail};
use noiria_core::pak::{self, PackReport, PakFormat};

use crate::font_subset;
use crate::jpeg_opt;
use crate::webp_fast::{self, Effort};

/// 既定で pak から外すゴミ（ドットファイル/ドットディレクトリは名前の先頭が `.` で判定）。
/// 名前は ASCII 大文字小文字を区別せず、ベース名に対して照合する。
const JUNK_NAMES: &[&str] = &["thumbs.db", "desktop.ini"];
const JUNK_SUFFIXES: &[&str] = &["~", ".bak", ".tmp"];

/// フォントのサブセット化で文字を拾うテキスト資産の拡張子。
const TEXT_EXTS: &[&str] = &["ks", "ts", "json", "txt"];

/// `--preset`。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Preset {
    /// 画素・音声とも元と完全一致する変換だけ。
    #[default]
    Lossless,
    /// 画像は near-lossless（RGB 誤差 ±1）、1 秒超の WAV は OGG Vorbis q8。
    Balanced,
    /// `Balanced` に加え、不透明画像は 4:4:4 JPEG も候補にし、OGG は q6。
    Compact,
}

/// pak へ格納するときの変換設定（`noiria-pack` / `noiria-export` 共通）。
/// どの変換も、元より小さく、かつエンジンのデコーダで検証できた場合だけ採用する。
#[derive(Clone, Debug)]
pub struct Compression {
    pub preset: Preset,
    pub format: PakFormat,
    pub font_subset: font_subset::Mode,
    /// `--font-extra-chars`: サブセットに必ず残す文字。
    pub font_extra_chars: String,
    /// `.png` を NIMG の候補にする（`--no-nimg` で false）。
    pub nimg: bool,
    /// `.png` を WebP ロスレス（高速デコード向けサブセット VP8L）の候補にする（`--no-webp` で false）。
    pub webp: bool,
    pub webp_effort: Effort,
    /// near-lossless 量子化レベル（`0` = 無効、`1` = grid ±1、`2` = grid ±2）。
    /// `None` のときはプリセット既定（`Lossless => 0`, `Balanced / Compact => 1`）。
    pub near_lossless: Option<u8>,
    /// `Lossless` でも完全透明画素（`α == 0`）の不可視 RGB を 0 にする（`--strip-invisible-rgb`）。
    /// `Balanced` / `Compact` および `near_lossless >= 1` では常に有効（保護画像を除く）。
    pub strip_invisible_rgb: bool,
    /// `Compact` の JPEG 品質（1..=100）。
    pub jpeg_quality: u8,
    /// JPEG エンコード時に DRI + RST0..RST7 リスタートマーカーを挿入する（`--jpeg-dri auto|off`）。
    pub jpeg_dri: bool,
    /// `.wav` を wav-flac (pak codec=2) へ可逆変換する（`--no-flac` で false）。
    pub flac: bool,
    /// `Balanced` / `Compact` で 1 秒超の `.wav` を OGG Vorbis にする（PATH 上の ffmpeg を使う。
    /// `--audio-ogg=off` で false）。
    pub audio_ogg: bool,
}

impl Default for Compression {
    fn default() -> Self {
        Self {
            preset: Preset::Lossless,
            format: PakFormat::Npk2,
            font_subset: font_subset::Mode::Safe,
            font_extra_chars: String::new(),
            nimg: true,
            webp: true,
            webp_effort: Effort::Default,
            near_lossless: None,
            strip_invisible_rgb: false,
            jpeg_quality: 92,
            jpeg_dri: true,
            flac: true,
            audio_ogg: true,
        }
    }
}

impl Compression {
    /// 可逆な WebP / wav-flac 変換だけを個別に選ぶ（NIMG・フォント・OGG は使わない）。
    pub fn only(webp: bool, flac: bool) -> Self {
        Self {
            font_subset: font_subset::Mode::Off,
            nimg: false,
            webp,
            flac,
            audio_ogg: false,
            ..Self::default()
        }
    }

    /// 実効の near-lossless レベル（`0` / `1` / `2`）。
    pub fn effective_near_lossless(&self) -> u8 {
        self.near_lossless.unwrap_or(match self.preset {
            Preset::Lossless => 0,
            Preset::Balanced | Preset::Compact => 1,
        })
    }

    /// 非保護画像に対して完全透明画素の不可視 RGB ゼロ化を行うか。
    pub fn effective_strip_invisible_rgb(&self) -> bool {
        self.strip_invisible_rgb
            || self.preset != Preset::Lossless
            || self.effective_near_lossless() > 0
    }
}

#[derive(Clone, Debug)]
pub struct PackOptions {
    /// 除外パターン（glob。`*` は `/` を跨がない、`**` は跨ぐ、`?` は 1 文字）。
    /// `/` を含まないパターンはベース名（ファイル名/ディレクトリ名）に、含むパターンは
    /// ゲームディレクトリからの相対パス全体に照合する。ディレクトリに一致すれば配下ごと除外。
    pub exclude: Vec<String>,
    /// `game.json` の `pack.exclude` を読んで除外に加える（`--no-project-excludes` で false）。
    pub project_excludes: bool,
    /// ドットファイル/ディレクトリと既知のゴミ（`Thumbs.db` `desktop.ini` `*~` `*.bak` `*.tmp`）を除外する。
    pub default_excludes: bool,
    /// 走査しないパス（出力先ディレクトリ・出力 pak 自身など）。未作成でもよい。
    pub skip_paths: Vec<PathBuf>,
    pub compression: Compression,
}

impl PackOptions {
    /// 除外は既定のまま、変換は [`Compression::only`]。
    pub fn new(webp: bool, flac: bool) -> Self {
        Self::with_compression(Compression::only(webp, flac))
    }

    pub fn with_compression(compression: Compression) -> Self {
        Self {
            exclude: Vec::new(),
            project_excludes: true,
            default_excludes: true,
            skip_paths: Vec::new(),
            compression,
        }
    }
}

#[derive(Clone, Debug)]
pub struct PackedEntry {
    pub path: String,
    /// 変換前（ディスク上）のバイト数。
    pub plain_len: u64,
    /// 変換後（pak の DEFLATE 前）のバイト数。変換しなければ `plain_len` と同じ。
    pub packed_len: u64,
    /// 採用した変換（`nimg` `webp` `jpeg` `ogg` `wav-flac` `font-subset`。near-lossless は
    /// `nimg (grid±1)` のように付記）。
    pub conversion: Option<&'static str>,
}

pub struct PackOutput {
    pub pak: Vec<u8>,
    pub report: PackReport,
    /// pak に入ったエントリ（キー順）。
    pub entries: Vec<PackedEntry>,
    /// エンコーダの出力が検証に通らず無変換へフォールバックした等の警告。
    pub warnings: Vec<String>,
    /// pak に入れなかったファイルと、その規則（パス順）。除外ディレクトリは配下のファイルを 1 件ずつ列挙する。
    pub excluded: Vec<ExcludedEntry>,
    /// 重複排除でデータ本体を共有したエントリ数（元の重複先を除く）。
    pub dedup_count: usize,
    /// 重複排除で削減した格納バイト数。
    pub dedup_bytes_saved: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExcludeSource {
    /// `--out` / 出力 pak 自身。
    Output,
    Default,
    /// `game.json` の `pack.exclude`。
    Project,
    /// `--exclude`。
    Cli,
}

impl ExcludeSource {
    pub fn label(self) -> &'static str {
        match self {
            ExcludeSource::Output => "output",
            ExcludeSource::Default => "default",
            ExcludeSource::Project => "project",
            ExcludeSource::Cli => "cli",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ExcludedEntry {
    pub path: String,
    pub source: ExcludeSource,
    /// 当たった規則（glob や既定規則名。`output` は空）。
    pub rule: String,
}

impl ExcludedEntry {
    /// `autotest/a.txt  (project: autotest/**)` の形。
    pub fn describe(&self) -> String {
        if self.rule.is_empty() {
            format!("{}  ({})", self.path, self.source.label())
        } else {
            format!("{}  ({}: {})", self.path, self.source.label(), self.rule)
        }
    }
}

/// `除外 3 件（default 0 / project 3 / cli 0 / output 0）` の 1 行要約。
pub fn excluded_summary(excluded: &[ExcludedEntry]) -> String {
    let n = |s: ExcludeSource| excluded.iter().filter(|e| e.source == s).count();
    format!(
        "除外 {} 件（default {} / project {} / cli {} / output {}）",
        excluded.len(),
        n(ExcludeSource::Default),
        n(ExcludeSource::Project),
        n(ExcludeSource::Cli),
        n(ExcludeSource::Output)
    )
}

/// 変換ごとの `nimg 変換: 3 件, 削減 1234 バイト` 行（変換名順。何も変換しなければ空）。
pub fn conversion_summary(entries: &[PackedEntry]) -> Vec<String> {
    let mut by: BTreeMap<&str, (usize, u64)> = BTreeMap::new();
    for e in entries {
        if let Some(c) = e.conversion {
            let s = by.entry(c).or_default();
            s.0 += 1;
            s.1 += e.plain_len.saturating_sub(e.packed_len);
        }
    }
    by.into_iter()
        .map(|(c, (n, saved))| format!("{c} 変換: {n} 件, 削減 {saved} バイト"))
        .collect()
}

/// パック結果サマリ用のアセットカテゴリ。
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum AssetCategory {
    Image,
    Font,
    Audio,
    Other,
}

impl AssetCategory {
    pub fn from_path(path: &str) -> Self {
        match extension(path).as_str() {
            "png" | "jpg" | "jpeg" | "webp" | "bmp" | "gif" | "nimg" => Self::Image,
            "ttf" | "ttc" | "otf" => Self::Font,
            "wav" | "ogg" | "mp3" | "flac" => Self::Audio,
            _ => Self::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Image => "画像",
            Self::Font => "フォント",
            Self::Audio => "音声",
            Self::Other => "その他",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CategoryStats {
    pub count: usize,
    pub plain_len: u64,
    pub packed_len: u64,
}

/// エントリ一覧をカテゴリ別（画像 / フォント / 音声 / その他）に集計する（0 件のカテゴリは省く）。
pub fn category_breakdown(entries: &[PackedEntry]) -> Vec<(AssetCategory, CategoryStats)> {
    let mut by: BTreeMap<AssetCategory, CategoryStats> = BTreeMap::new();
    for e in entries {
        let s = by.entry(AssetCategory::from_path(&e.path)).or_default();
        s.count += 1;
        s.plain_len += e.plain_len;
        s.packed_len += e.packed_len;
    }
    by.into_iter().collect()
}

/// カテゴリ別のサイズ内訳と削減率の整形済み行一覧。
pub fn category_summary(entries: &[PackedEntry]) -> Vec<String> {
    category_breakdown(entries)
        .into_iter()
        .map(|(cat, s)| {
            let delta = if s.plain_len > 0 && s.packed_len < s.plain_len {
                let pct = (1.0 - s.packed_len as f64 / s.plain_len as f64) * 100.0;
                format!("-{pct:.1}%")
            } else {
                "0.0%".to_string()
            };
            format!(
                "  {}: {} 件, {} → {} バイト ({delta})",
                cat.label(),
                s.count,
                s.plain_len,
                s.packed_len,
            )
        })
        .collect()
}

/// `noiria-pack` と `noiria-export` の共通 CLI フラグ。
pub struct CommonPackCli {
    pub game: Option<PathBuf>,
    pub out: Option<PathBuf>,
    pub exclude: Vec<String>,
    pub default_excludes: bool,
    pub project_excludes: bool,
    pub list: bool,
    pub list_excluded: bool,
    pub compression: Compression,
}

impl Default for CommonPackCli {
    fn default() -> Self {
        Self {
            game: None,
            out: None,
            exclude: Vec::new(),
            default_excludes: true,
            project_excludes: true,
            list: false,
            list_excluded: false,
            compression: Compression::default(),
        }
    }
}

impl CommonPackCli {
    /// `argv[*i]` が共通フラグなら消費して `Ok(true)` を返す（値を `--flag value` で取る
    /// フラグは `*i` を 1 進める）。
    pub fn try_consume(&mut self, argv: &[String], i: &mut usize) -> Result<bool> {
        let arg = argv[*i].as_str();
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) if n.starts_with("--") => (n, Some(v)),
            _ => (arg, None),
        };
        let value = |i: &mut usize| -> Result<String> {
            if let Some(v) = inline {
                return Ok(v.to_string());
            }
            let v = argv
                .get(*i + 1)
                .with_context(|| format!("{name} には値が必要です"))?;
            *i += 1;
            Ok(v.clone())
        };
        let bad =
            |v: &str, allowed: &str| anyhow::anyhow!("{name} に不明な値です: {v}（{allowed}）");
        let c = &mut self.compression;
        match name {
            "--game" => self.game = Some(value(i)?.into()),
            "--out" => self.out = Some(value(i)?.into()),
            "--exclude" => self.exclude.push(value(i)?),
            "--preset" => {
                c.preset = match value(i)?.as_str() {
                    "lossless" => Preset::Lossless,
                    "balanced" => Preset::Balanced,
                    "compact" => Preset::Compact,
                    v => return Err(bad(v, "lossless / balanced / compact")),
                }
            }
            "--pak-format" => {
                c.format = match value(i)?.as_str() {
                    "npk2" => PakFormat::Npk2,
                    "npk1" => PakFormat::Npk1,
                    v => return Err(bad(v, "npk2 / npk1")),
                }
            }
            "--font-subset" => {
                c.font_subset = match value(i)?.as_str() {
                    "used" => font_subset::Mode::Used,
                    "safe" => font_subset::Mode::Safe,
                    "jis-l1" => font_subset::Mode::JisL1,
                    "off" => font_subset::Mode::Off,
                    v => return Err(bad(v, "used / safe / jis-l1 / off")),
                }
            }
            "--font-extra-chars" => c.font_extra_chars.push_str(&value(i)?),
            "--webp-effort" => {
                c.webp_effort = match value(i)?.as_str() {
                    "default" => Effort::Default,
                    "high" => Effort::High,
                    v => return Err(bad(v, "default / high")),
                }
            }
            "--near-lossless" => {
                let v = value(i)?;
                c.near_lossless = Some(match v.as_str() {
                    "0" => 0,
                    "1" => 1,
                    "2" => 2,
                    _ => return Err(bad(&v, "0 / 1 / 2")),
                });
            }
            "--jpeg-quality" => {
                let v = value(i)?;
                c.jpeg_quality = v
                    .parse()
                    .ok()
                    .filter(|q| (1..=100).contains(q))
                    .ok_or_else(|| bad(&v, "1〜100 の整数"))?;
            }
            "--jpeg-dri" => {
                c.jpeg_dri = match value(i)?.as_str() {
                    "auto" => true,
                    "off" => false,
                    v => return Err(bad(v, "auto / off")),
                }
            }
            "--audio-ogg" => {
                c.audio_ogg = match value(i)?.as_str() {
                    "auto" => true,
                    "off" => false,
                    v => return Err(bad(v, "auto / off")),
                }
            }
            _ if inline.is_some() => return Ok(false),
            "--no-default-excludes" => self.default_excludes = false,
            "--no-project-excludes" => self.project_excludes = false,
            "--list" => self.list = true,
            "--list-excluded" => self.list_excluded = true,
            "--no-nimg" => c.nimg = false,
            "--no-webp" => c.webp = false,
            "--no-flac" => c.flac = false,
            "--strip-invisible-rgb" => c.strip_invisible_rgb = true,
            _ => return Ok(false),
        }
        Ok(true)
    }

    pub fn pack_options(&self) -> PackOptions {
        PackOptions {
            exclude: self.exclude.clone(),
            project_excludes: self.project_excludes,
            default_excludes: self.default_excludes,
            skip_paths: Vec::new(),
            compression: self.compression.clone(),
        }
    }
}

/// `--list` / `--list-excluded`、カテゴリ内訳・変換の要約と除外件数要約の共通出力。
pub fn print_pack_listing(
    entries: &[PackedEntry],
    excluded: &[ExcludedEntry],
    list: bool,
    list_excluded: bool,
) {
    let cats = category_summary(entries);
    if !cats.is_empty() {
        println!("カテゴリ別内訳:");
        for line in cats {
            println!("{line}");
        }
    }
    for line in conversion_summary(entries) {
        println!("{line}");
    }
    if list {
        for e in entries {
            match e.conversion {
                Some(c) => println!(
                    "  {}  {} → {} バイト  [{c}]",
                    e.path, e.plain_len, e.packed_len
                ),
                None => println!("  {}  {} バイト", e.path, e.plain_len),
            }
        }
    }
    println!("{}", excluded_summary(excluded));
    if list_excluded {
        for e in excluded {
            println!("  除外: {}", e.describe());
        }
    }
}

/// `game_dir` 配下を再帰的に走査し、`(相対パス, 平文バイト列)` を集めて NPK2 pak を作る。
/// 相対パスは OS に関わらず常に `/` 区切り（`noiria_core::pak` の index キーと揃える）。
/// `exclude` は glob（[`PackOptions::exclude`]）。既定除外は有効（ドットファイル・ゴミ）。
/// 警告は stderr へ出す（構造化して受け取りたい場合は [`pack_dir_with`]）。
/// `webp` / `flac` は [`Compression::only`] の可逆変換（画像は `.png` パスのまま中身だけ
/// WebP に、WAV は読込時に元の WAV バイト列を完全復元する wav-flac (pak codec=2) にする）。
pub fn pack_dir(
    game_dir: &Path,
    key: &[u8; 32],
    exclude: &[String],
    webp: bool,
    flac: bool,
) -> Result<(Vec<u8>, PackReport)> {
    let mut opts = PackOptions::new(webp, flac);
    opts.exclude = exclude.to_vec();
    let out = pack_dir_with(game_dir, key, &opts)?;
    for w in &out.warnings {
        eprintln!("警告: {w}");
    }
    Ok((out.pak, out.report))
}

/// [`PackOptions::compression`] に従って変換しながら pak を作る。変換は 1 エントリずつ
/// 独立なので全コアで並列に行い、結果は並列度によらず同じになる。
pub fn pack_dir_with(game_dir: &Path, key: &[u8; 32], opts: &PackOptions) -> Result<PackOutput> {
    pack_with_encoders(game_dir, key, opts, &Encoders::default())
}

type WebpEncoder = fn(u32, u32, &[u8], Effort) -> Option<Vec<u8>>;

/// 外部に依存するエンコーダ。テストで「デコードし直すと元と一致しない」エンコーダや、
/// ffmpeg の代わりを差し込むために分離してある。
struct Encoders {
    webp: WebpEncoder,
    flac: fn(&[u8]) -> Option<Vec<u8>>,
    /// (WAV, Vorbis 品質) → OGG。
    ogg: fn(&[u8], u8) -> Option<Vec<u8>>,
}

impl Default for Encoders {
    fn default() -> Self {
        Self {
            webp: webp_fast::encode,
            flac: crate::flac_enc::try_encode,
            ogg: ffmpeg_vorbis,
        }
    }
}

fn pack_with_encoders(
    game_dir: &Path,
    key: &[u8; 32],
    opts: &PackOptions,
    enc: &Encoders,
) -> Result<PackOutput> {
    let project = read_project_config(game_dir, opts.project_excludes)?;
    let matcher = Matcher::new(game_dir, opts, &project.exclude)?;
    let mut files: Vec<(String, PathBuf)> = Vec::new();
    let mut excluded: Vec<ExcludedEntry> = Vec::new();
    walk(&matcher, &matcher.root, "", &mut files, &mut excluded)?;
    excluded.sort_by(|a, b| a.path.cmp(&b.path));
    check_protected(&excluded, &project.main)?;
    // 決定的な出力にするためパス順にソートしておく（entry_id の割当もこの順になる）。
    files.sort_by(|a, b| a.0.cmp(&b.0));
    check_duplicate_keys(files.iter().map(|(k, _)| k.as_str()))?;

    let mut entries: Vec<(String, Vec<u8>)> = Vec::with_capacity(files.len());
    let mut infos: Vec<PackedEntry> = Vec::with_capacity(files.len());
    for (key_path, path) in files {
        let bytes = std::fs::read(&path)
            .with_context(|| format!("ファイルが読めません: {}", path.display()))?;
        infos.push(PackedEntry {
            path: key_path.clone(),
            plain_len: bytes.len() as u64,
            packed_len: bytes.len() as u64,
            conversion: None,
        });
        entries.push((key_path, bytes));
    }

    let converted = convert_all(&entries, &opts.compression, enc);
    let mut warnings = Vec::new();
    let mut webp_converted_count = 0usize;
    let mut webp_bytes_saved = 0u64;
    let mut flac_blobs: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for (((path, bytes), info), conv) in entries.iter_mut().zip(infos.iter_mut()).zip(converted) {
        warnings.extend(conv.warnings.into_iter().map(|w| format!("{path}: {w}")));
        if let Some((new, label)) = conv.bytes {
            if label.starts_with("webp") {
                webp_converted_count += 1;
                webp_bytes_saved += (bytes.len() - new.len()) as u64;
            }
            info.conversion = Some(label);
            info.packed_len = new.len() as u64;
            *bytes = new;
        } else if let Some(blob) = conv.flac {
            info.conversion = Some("wav-flac");
            info.packed_len = blob.len() as u64;
            flac_blobs.insert(path.clone(), blob);
        }
    }

    let (pak_bytes, mut report, dedup_count, dedup_bytes_saved) = if has_exact_duplicates(&entries)
    {
        build_dedup_pak(entries, &mut flac_blobs, key, opts.compression.format)
    } else {
        let (pak_bytes, report) =
            pak::build_with_special_codec(entries, key, opts.compression.format, |path, _| {
                flac_blobs
                    .remove(path)
                    .map(|blob| (pak::CODEC_WAV_FLAC, blob))
            });
        (pak_bytes, report, 0, 0)
    };
    report.webp_converted_count = webp_converted_count;
    report.webp_bytes_saved = webp_bytes_saved;
    // build はファイルを差し替えた後のバイト列しか見ないので、元サイズはディスク上の合計に戻す。
    report.total_plain_len = infos.iter().map(|e| e.plain_len).sum();
    Ok(PackOutput {
        pak: pak_bytes,
        report,
        entries: infos,
        warnings,
        excluded,
        dedup_count,
        dedup_bytes_saved,
    })
}

fn has_exact_duplicates(entries: &[(String, Vec<u8>)]) -> bool {
    let mut seen: HashMap<&[u8], ()> = HashMap::with_capacity(entries.len());
    for (_, bytes) in entries {
        if seen.insert(bytes.as_slice(), ()).is_some() {
            return true;
        }
    }
    false
}

/// NPK1/NPK2 仕様の範囲内で完全同一データ（同じ codec・格納バイト列・元長・CRC32）のエントリを
/// インデックス共有するビルダー。同一平文に対して同じ `(offset, stored_len, entry_id)` を参照する
/// ため、既存の `noiria_core::pak::Pak`（`read` / `entry_reader`）と完全互換で、
/// 異なる平文間での nonce 再利用も起きない。
fn build_dedup_pak(
    entries: Vec<(String, Vec<u8>)>,
    flac_blobs: &mut BTreeMap<String, Vec<u8>>,
    key: &[u8; 32],
    format: PakFormat,
) -> (Vec<u8>, PackReport, usize, u64) {
    const HEADER_LEN: usize = 48;
    const INDEX_ENTRY_ID: u64 = u64::MAX;

    let (magic, version): (&[u8; 4], u16) = match format {
        PakFormat::Npk1 => (b"NPK1", 1),
        PakFormat::Npk2 => (b"NPK2", 2),
    };
    let apply_keystream = |entry_id: u64, data: &mut [u8]| {
        let mut nonce = [0u8; 12];
        nonce[0..4].copy_from_slice(magic);
        nonce[4..12].copy_from_slice(&entry_id.to_le_bytes());
        match format {
            PakFormat::Npk1 => noiria_core::crypto::apply_keystream(key, &nonce, 0, data),
            PakFormat::Npk2 => noiria_core::crypto::aes::apply_keystream(key, &nonce, 0, data),
        }
    };

    let mut out = vec![0u8; HEADER_LEN];
    struct EntryMeta {
        path: String,
        offset: u64,
        stored_len: u64,
        plain_len: u64,
        codec: u8,
        crc32: u32,
        entry_id: u64,
    }
    #[derive(Hash, PartialEq, Eq)]
    struct DedupKey {
        codec: u8,
        plain_len: u64,
        crc32: u32,
        stored_bytes: Vec<u8>,
    }
    struct StoredSpan {
        offset: u64,
        stored_len: u64,
        entry_id: u64,
    }
    let mut index_entries: Vec<EntryMeta> = Vec::with_capacity(entries.len());
    let mut dedup_map: HashMap<DedupKey, StoredSpan> = HashMap::new();
    let mut codec_stored_count = 0usize;
    let mut codec_deflate_count = 0usize;
    let mut codec_wav_flac_count = 0usize;
    let mut flac_bytes_saved = 0u64;
    let mut total_plain_len = 0u64;
    let mut dedup_count = 0usize;
    let mut dedup_bytes_saved = 0u64;

    for (raw_id, (path, plain)) in entries.into_iter().enumerate() {
        let entry_id = raw_id as u64;
        let plain_len = plain.len() as u64;
        total_plain_len += plain_len;
        let crc = noiria_core::crc32::crc32(&plain);
        let (codec, stored_bytes) = if let Some(blob) = flac_blobs.remove(&path) {
            (pak::CODEC_WAV_FLAC, blob)
        } else if pak::is_precompressed_ext(&path) {
            (pak::CODEC_STORED, plain)
        } else {
            let compressed = noiria_core::codec::deflate::deflate_compress(&plain);
            if compressed.len() < plain.len() {
                (pak::CODEC_DEFLATE, compressed)
            } else {
                (pak::CODEC_STORED, plain)
            }
        };
        match codec {
            pak::CODEC_STORED => codec_stored_count += 1,
            pak::CODEC_DEFLATE => codec_deflate_count += 1,
            pak::CODEC_WAV_FLAC => {
                codec_wav_flac_count += 1;
                flac_bytes_saved += plain_len.saturating_sub(stored_bytes.len() as u64);
            }
            _ => unreachable!(),
        }

        let dedup_key = DedupKey {
            codec,
            plain_len,
            crc32: crc,
            stored_bytes,
        };
        if let Some(span) = dedup_map.get(&dedup_key) {
            dedup_count += 1;
            dedup_bytes_saved += span.stored_len;
            index_entries.push(EntryMeta {
                path,
                offset: span.offset,
                stored_len: span.stored_len,
                plain_len,
                codec,
                crc32: crc,
                entry_id: span.entry_id,
            });
        } else {
            let mut cipher = dedup_key.stored_bytes.clone();
            apply_keystream(entry_id, &mut cipher);
            let offset = out.len() as u64;
            let stored_len = cipher.len() as u64;
            out.extend_from_slice(&cipher);
            dedup_map.insert(
                dedup_key,
                StoredSpan {
                    offset,
                    stored_len,
                    entry_id,
                },
            );
            index_entries.push(EntryMeta {
                path,
                offset,
                stored_len,
                plain_len,
                codec,
                crc32: crc,
                entry_id,
            });
        }
    }

    let mut index_plain = Vec::new();
    index_plain.extend_from_slice(&(index_entries.len() as u32).to_le_bytes());
    for e in &index_entries {
        let pb = e.path.as_bytes();
        index_plain.extend_from_slice(&(pb.len() as u16).to_le_bytes());
        index_plain.extend_from_slice(pb);
        index_plain.extend_from_slice(&e.offset.to_le_bytes());
        index_plain.extend_from_slice(&e.stored_len.to_le_bytes());
        index_plain.extend_from_slice(&e.plain_len.to_le_bytes());
        index_plain.push(e.codec);
        index_plain.extend_from_slice(&e.crc32.to_le_bytes());
        index_plain.extend_from_slice(&e.entry_id.to_le_bytes());
    }
    let index_plain_len = index_plain.len() as u64;
    let index_crc32 = noiria_core::crc32::crc32(&index_plain);
    let mut index_cipher = noiria_core::codec::deflate::deflate_compress(&index_plain);
    apply_keystream(INDEX_ENTRY_ID, &mut index_cipher);
    let index_ofs = out.len() as u64;
    let index_len = index_cipher.len() as u64;
    out.extend_from_slice(&index_cipher);

    let mut key_check = [0u8; 8];
    match format {
        PakFormat::Npk1 => noiria_core::crypto::apply_keystream(key, &[0u8; 12], 0, &mut key_check),
        PakFormat::Npk2 => {
            noiria_core::crypto::aes::apply_keystream(key, &[0u8; 12], 0, &mut key_check)
        }
    }
    let mut hdr = [0u8; HEADER_LEN];
    hdr[0..4].copy_from_slice(magic);
    hdr[4..6].copy_from_slice(&version.to_le_bytes());
    hdr[8..16].copy_from_slice(&key_check);
    hdr[16..24].copy_from_slice(&index_ofs.to_le_bytes());
    hdr[24..32].copy_from_slice(&index_len.to_le_bytes());
    hdr[32..40].copy_from_slice(&index_plain_len.to_le_bytes());
    hdr[40..44].copy_from_slice(&index_crc32.to_le_bytes());
    out[..HEADER_LEN].copy_from_slice(&hdr);

    let report = PackReport {
        entry_count: index_entries.len(),
        codec_stored_count,
        codec_deflate_count,
        total_plain_len,
        total_pak_len: out.len() as u64,
        webp_converted_count: 0,
        webp_bytes_saved: 0,
        flac_converted_count: codec_wav_flac_count,
        flac_bytes_saved,
    };
    (out, report, dedup_count, dedup_bytes_saved)
}

/// 1 エントリの変換結果。
#[derive(Default)]
struct Converted {
    /// 中身の差し替えと変換名（パスは元のまま。エンジンはマジックバイトで判別する）。
    bytes: Option<(Vec<u8>, &'static str)>,
    /// wav-flac (pak codec=2) として格納する blob。
    flac: Option<Vec<u8>>,
    warnings: Vec<String>,
}

fn extension(path: &str) -> String {
    path.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// 全エントリを並列に変換する（大きいものから取り、最後に 1 スレッドだけ長く走るのを避ける）。
fn convert_all(entries: &[(String, Vec<u8>)], c: &Compression, enc: &Encoders) -> Vec<Converted> {
    let chars = (c.font_subset != font_subset::Mode::Off
        && entries.iter().any(|(p, _)| extension(p) == "ttf"))
    .then(|| {
        let texts: Vec<_> = entries
            .iter()
            .filter(|(p, _)| TEXT_EXTS.contains(&extension(p).as_str()))
            .map(|(_, b)| String::from_utf8_lossy(b))
            .collect();
        font_subset::charset(
            c.font_subset,
            texts.iter().map(|t| t.as_ref()),
            &c.font_extra_chars,
        )
    });
    let mut order: Vec<usize> = (0..entries.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(entries[i].1.len()));
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(entries.len());
    let mut results: Vec<Converted> = entries.iter().map(|_| Converted::default()).collect();
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                s.spawn(|| {
                    let mut done = Vec::new();
                    while let Some(&i) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let (path, data) = &entries[i];
                        done.push((i, convert_entry(path, data, c, chars.as_ref(), enc)));
                    }
                    done
                })
            })
            .collect();
        for h in handles {
            let done = h.join().unwrap_or_else(|e| std::panic::resume_unwind(e));
            for (i, r) in done {
                results[i] = r;
            }
        }
    });
    results
}

fn convert_entry(
    path: &str,
    data: &[u8],
    c: &Compression,
    chars: Option<&BTreeSet<char>>,
    enc: &Encoders,
) -> Converted {
    match (extension(path).as_str(), chars) {
        ("png", _) => convert_png(path, data, c, enc),
        ("wav", _) => convert_wav(data, c, enc),
        ("ttf", Some(chars)) => match font_subset::subset(data, chars) {
            Ok(sub) if sub.len() < data.len() => Converted {
                bytes: Some((sub, "font-subset")),
                ..Converted::default()
            },
            Ok(_) => Converted::default(),
            Err(e) => Converted {
                warnings: vec![format!(
                    "フォントをサブセット化できないため元のまま格納します: {e:#}"
                )],
                ..Converted::default()
            },
        },
        _ => Converted::default(),
    }
}

/// 非可逆・near-lossless 変換をしない画像（トランジション用のルール画像とアプリアイコン）。
fn is_protected_image(path: &str) -> bool {
    let mut parts = path.split('/');
    let name = parts.next_back().unwrap_or("");
    name.eq_ignore_ascii_case("icon.png") || parts.any(|p| p.eq_ignore_ascii_case("rule"))
}

/// PNG を NIMG / WebP / JPEG の候補へ変換し、検証に通った中で最小のものを採る
/// （元の PNG より小さくなければ変換しない）。
fn convert_png(path: &str, png: &[u8], c: &Compression, enc: &Encoders) -> Converted {
    let mut out = Converted::default();
    let protected = is_protected_image(path);
    let grid_level = if protected {
        0
    } else {
        c.effective_near_lossless()
    };
    let strip_rgb = !protected && c.effective_strip_invisible_rgb();
    let try_jpeg = c.preset == Preset::Compact && !protected;
    if !(c.nimg || c.webp || try_jpeg) {
        return out;
    }
    let Ok(img) = noiria_core::codec::png::decode(png) else {
        return out;
    };
    let (w, h) = (img.width, img.height);
    let mut preprocessed = None;
    let mut stripped_only = false;
    if grid_level > 0 {
        let mut q = img.rgba.clone();
        webp_fast::near_lossless_grid_level(&mut q, grid_level);
        preprocessed = Some(q);
    } else if strip_rgb {
        let mut q = img.rgba.clone();
        if webp_fast::strip_invisible_rgb(&mut q) {
            preprocessed = Some(q);
            stripped_only = true;
        }
    }
    let pixels = preprocessed.as_deref().unwrap_or(&img.rgba);
    let nimg_label = match (grid_level, stripped_only) {
        (0, false) => "nimg",
        (0, true) => "nimg (strip-rgb)",
        (1, _) => "nimg (grid±1)",
        (2, _) => "nimg (grid±2)",
        _ => "nimg (grid)",
    };
    let webp_label = match (grid_level, stripped_only) {
        (0, false) => "webp",
        (0, true) => "webp (strip-rgb)",
        (1, _) => "webp (grid±1)",
        (2, _) => "webp (grid±2)",
        _ => "webp (grid)",
    };
    let mut best: Option<(Vec<u8>, &'static str)> = None;
    let mut offer = |bytes: Vec<u8>, label: &'static str| {
        if bytes.len() < best.as_ref().map_or(png.len(), |b| b.0.len()) {
            best = Some((bytes, label));
        }
    };
    let decodes_exactly = |res: Result<(u32, u32, Vec<u8>)>| {
        res.is_ok_and(|(dw, dh, back)| (dw, dh) == (w, h) && back == pixels)
    };
    if c.nimg {
        match noiria_core::codec::nimg::encode(w, h, pixels, 4) {
            Ok(b) if decodes_exactly(noiria_core::codec::nimg::decode_rgba(&b)) => {
                offer(b, nimg_label)
            }
            Ok(_) => out
                .warnings
                .push("NIMG をデコードし直すと画素が一致しないため使いません".into()),
            Err(_) => {}
        }
    }
    if c.webp
        && let Some(b) = (enc.webp)(w, h, pixels, c.webp_effort)
    {
        if decodes_exactly(noiria_core::codec::webp::decode_rgba(&b)) {
            offer(b, webp_label);
        } else {
            out.warnings
                .push("WebP をデコードし直すと画素が一致しないため使いません".into());
        }
    }
    if try_jpeg
        && img.rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255)
        && let Some(b) = encode_jpeg(w, h, &img.rgba, c.jpeg_quality, c.jpeg_dri)
    {
        if noiria_core::codec::jpeg::decode(&b).is_ok_and(|j| (j.width, j.height) == (w, h)) {
            offer(b, "jpeg");
        } else {
            out.warnings
                .push("JPEG をエンジンでデコードできないため使いません".into());
        }
    }
    out.bytes = best;
    out
}

/// 4:4:4（クロマ間引きなし）のベースライン JPEG（2-pass 最適ハフマン符号 + 任意で DRI/RST）。
fn encode_jpeg(w: u32, h: u32, rgba: &[u8], quality: u8, dri: bool) -> Option<Vec<u8>> {
    let rgb: Vec<u8> = rgba
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[0], p[1], p[2]])
        .collect();
    let mut raw = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut raw, quality)
        .encode(&rgb, w, h, image::ExtendedColorType::Rgb8)
        .ok()?;
    let target_strips = if dri {
        jpeg_opt::DEFAULT_RESTART_STRIPS
    } else {
        0
    };
    Some(jpeg_opt::optimize(&raw, target_strips).unwrap_or(raw))
}

/// WAV を OGG Vorbis（非可逆、1 秒超・Balanced/Compact のみ）と wav-flac（可逆）の候補へ
/// 変換し、小さい方を採る。OGG は `.wav` パスのまま格納し、エンジンがマジックバイトで判別する。
fn convert_wav(wav: &[u8], c: &Compression, enc: &Encoders) -> Converted {
    let mut out = Converted::default();
    if c.flac
        && let Some(blob) = (enc.flac)(wav)
    {
        if noiria_core::codec::flac_subset::decode_wav(&blob).is_ok_and(|back| back == wav) {
            out.flac = Some(blob);
        } else {
            out.warnings.push(
                "wav-flac をデコードし直すと元の WAV と一致しないため、通常の圧縮で格納します"
                    .into(),
            );
        }
    }
    let quality = match c.preset {
        Preset::Lossless => return out,
        Preset::Balanced => 8,
        Preset::Compact => 6,
    };
    let Ok(header) = noiria_core::codec::wav::parse_header(&mut std::io::Cursor::new(wav)) else {
        return out;
    };
    let frame_bytes = header.channels as u64 * header.format.bytes_per_sample() as u64;
    let long_enough = header.sample_rate > 0
        && frame_bytes > 0
        && header.data_len / frame_bytes > u64::from(header.sample_rate);
    if !(c.audio_ogg && long_enough) {
        return out;
    }
    let Some(ogg) = (enc.ogg)(wav, quality) else {
        return out;
    };
    let matches = noiria_core::codec::vorbis::decode(&ogg).is_ok_and(|v| {
        (v.channels, v.sample_rate) == (header.channels, header.sample_rate)
            && !v.samples.is_empty()
    });
    if !matches {
        out.warnings
            .push("OGG をエンジンでデコードできないため使いません".into());
    } else if ogg.len() < out.flac.as_ref().map_or(wav.len(), Vec::len) {
        out.flac = None;
        out.bytes = Some((ogg, "ogg"));
    }
    out
}

/// PATH 上の ffmpeg（libvorbis 入り）で WAV を OGG Vorbis にする。無ければ `None`。
fn ffmpeg_vorbis(wav: &[u8], quality: u8) -> Option<Vec<u8>> {
    use std::io::{Read, Write};
    use std::process::{Command, Stdio};
    static AVAILABLE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let available = *AVAILABLE.get_or_init(|| {
        Command::new("ffmpeg")
            .args(["-hide_banner", "-encoders"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|o| {
                o.status.success() && String::from_utf8_lossy(&o.stdout).contains("libvorbis")
            })
    });
    if !available {
        return None;
    }
    let mut child = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "wav",
            "-i",
            "pipe:0",
        ])
        // bitexact: エンコーダのバージョン文字列と Ogg のシリアル番号を固定し、出力を決定的にする。
        .args([
            "-map_metadata",
            "-1",
            "-fflags",
            "+bitexact",
            "-flags:a",
            "+bitexact",
        ])
        .args([
            "-c:a",
            "libvorbis",
            "-q:a",
            &quality.to_string(),
            "-f",
            "ogg",
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdin = child.stdin.take()?;
    let mut stdout = child.stdout.take()?;
    let ogg = std::thread::scope(|s| {
        // 書き込みと読み出しを並行させないと、パイプが詰まって ffmpeg と相互に待ちになる。
        s.spawn(move || stdin.write_all(wav));
        let mut ogg = Vec::new();
        stdout.read_to_end(&mut ogg).ok().map(|_| ogg)
    });
    let status = child.wait().ok()?;
    ogg.filter(|o| status.success() && !o.is_empty())
}

/// ASCII の大文字小文字だけが違うキーは、Windows では共存できず Linux では別ファイルになる
/// ので、pak に入れると環境で挙動が変わる。エラーにする（完全一致の重複もここで捕まる）。
fn check_duplicate_keys<'a>(keys: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for key in keys {
        if let Some(prev) = seen.insert(key.to_ascii_lowercase(), key) {
            bail!(
                "pak のキーが重複しています（大文字小文字だけが違う名前は Windows では共存できず \
                 Linux では別ファイルになります）: {prev} と {key}"
            );
        }
    }
    Ok(())
}

/// `game.json` から pack に関係する部分だけ読んだもの（エンジン側の `GameConfig` は未知の
/// `pack` フィールドを無視するので、ここで独立に解釈する）。
struct ProjectConfig {
    exclude: Vec<String>,
    main: String,
}

/// `game.json` が無ければ既定値（保護だけが空振りする）。`read_excludes` が false のときは
/// `pack.exclude` を読まず、壊れた game.json も無視する（`--no-project-excludes`）。
fn read_project_config(game_dir: &Path, read_excludes: bool) -> Result<ProjectConfig> {
    let mut cfg = ProjectConfig {
        exclude: Vec::new(),
        main: "main.ts".to_string(),
    };
    let path = game_dir.join("game.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Ok(cfg);
    };
    match parse_project_config(&text) {
        Ok(parsed) => {
            cfg.main = parsed.main;
            if read_excludes {
                cfg.exclude = parsed.exclude;
            }
        }
        Err(e) if read_excludes => {
            return Err(e.context(format!(
                "game.json の pack 設定が不正です: {}",
                path.display()
            )));
        }
        Err(_) => {}
    }
    Ok(cfg)
}

fn parse_project_config(text: &str) -> Result<ProjectConfig> {
    let value: serde_json::Value =
        serde_json::from_str(text).context("game.json が JSON として読めません")?;
    let main = match value.get("main") {
        Some(serde_json::Value::String(s)) => s.clone(),
        _ => "main.ts".to_string(),
    };
    let mut exclude = Vec::new();
    match value.get("pack") {
        None => {}
        Some(serde_json::Value::Object(pack)) => match pack.get("exclude") {
            None => {}
            Some(serde_json::Value::Array(items)) => {
                for (i, item) in items.iter().enumerate() {
                    match item {
                        serde_json::Value::String(s) => exclude.push(s.clone()),
                        other => bail!(
                            "pack.exclude[{i}] は文字列でなければなりません（実際: {}）",
                            json_kind(other)
                        ),
                    }
                }
            }
            Some(other) => bail!(
                "pack.exclude は文字列の配列でなければなりません（実際: {}）",
                json_kind(other)
            ),
        },
        Some(other) => bail!(
            "pack はオブジェクト（{{\"exclude\": [...]}}）でなければなりません（実際: {}）",
            json_kind(other)
        ),
    }
    Ok(ProjectConfig { exclude, main })
}

fn json_kind(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "真偽値",
        serde_json::Value::Number(_) => "数値",
        serde_json::Value::String(_) => "文字列",
        serde_json::Value::Array(_) => "配列",
        serde_json::Value::Object(_) => "オブジェクト",
    }
}

/// `game.json` と、`main` が指すファイルは除外させない（起動できない pak を作らない）。
/// `main` が実在しない場合は検査しない（除外されたファイルの一覧にあるときだけエラー）。
fn check_protected(excluded: &[ExcludedEntry], main: &str) -> Result<()> {
    let main = normalize_pattern(main);
    for (what, name) in [
        ("game.json", "game.json"),
        ("main（game.json の \"main\"）", main.as_str()),
    ] {
        if let Some(e) = excluded.iter().find(|e| e.path == name) {
            bail!(
                "{what} が pak から除外されます（{}）。除外規則を見直してください: {name}",
                e.describe()
            );
        }
    }
    Ok(())
}

struct Matcher {
    /// 正規化（canonicalize）済みの走査ルート。
    root: PathBuf,
    skip: Vec<PathBuf>,
    /// (正規化した glob, 由来, 元の記述)。判定は既定 → project → cli の順。
    patterns: Vec<(String, ExcludeSource, String)>,
    default_excludes: bool,
}

impl Matcher {
    fn new(game_dir: &Path, opts: &PackOptions, project: &[String]) -> Result<Self> {
        let root = std::fs::canonicalize(game_dir)
            .with_context(|| format!("ゲームディレクトリが開けません: {}", game_dir.display()))?;
        let mut patterns = Vec::new();
        for (list, source) in [
            (project, ExcludeSource::Project),
            (opts.exclude.as_slice(), ExcludeSource::Cli),
        ] {
            for p in list {
                patterns.push((normalize_pattern(p), source, p.clone()));
            }
        }
        Ok(Self {
            root,
            skip: opts
                .skip_paths
                .iter()
                .map(|p| canonicalize_lossy(p))
                .collect(),
            patterns,
            default_excludes: opts.default_excludes,
        })
    }

    fn exclusion(&self, rel: &str, name: &str, path: &Path) -> Option<(ExcludeSource, String)> {
        if self.skip.iter().any(|s| s == path) {
            return Some((ExcludeSource::Output, String::new()));
        }
        if self.default_excludes
            && let Some(rule) = default_exclude_rule(name)
        {
            return Some((ExcludeSource::Default, rule));
        }
        self.patterns.iter().find_map(|(pat, source, original)| {
            let hit = if pat.contains('/') {
                glob_match(pat, rel)
            } else {
                glob_match(pat, name)
            };
            hit.then(|| (*source, original.clone()))
        })
    }
}

fn normalize_pattern(pat: &str) -> String {
    let p = pat.replace('\\', "/");
    p.trim_start_matches("./").trim_end_matches('/').to_string()
}

/// 既定除外に当たったとき、その規則名（ドットファイルは `.*`）。
fn default_exclude_rule(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    if name.starts_with('.') {
        return Some(".*".to_string());
    }
    if JUNK_NAMES.contains(&lower.as_str()) {
        return Some(name.to_string());
    }
    JUNK_SUFFIXES
        .iter()
        .find(|s| lower.ends_with(*s))
        .map(|s| format!("*{s}"))
}

/// 存在しないパス（これから作る出力先）も、存在する最も近い祖先を正規化して解決する。
fn canonicalize_lossy(path: &Path) -> PathBuf {
    if let Ok(p) = std::fs::canonicalize(path) {
        return p;
    }
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    match (abs.parent(), abs.file_name()) {
        (Some(parent), Some(name)) => canonicalize_lossy(parent).join(name),
        _ => abs,
    }
}

/// `*`（`/` を跨がない任意長）・`**`（`/` を跨ぐ）・`?`（`/` 以外の 1 文字）だけの glob。
fn glob_match(pattern: &str, text: &str) -> bool {
    fn go(p: &[char], t: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('*') => {
                let double = p.get(1) == Some(&'*');
                let rest = &p[if double { 2 } else { 1 }..];
                (0..=t.len()).any(|n| go(rest, &t[n..]) && (double || !t[..n].contains(&'/')))
            }
            Some('?') => t.first().is_some_and(|c| *c != '/') && go(&p[1..], &t[1..]),
            Some(c) => t.first() == Some(c) && go(&p[1..], &t[1..]),
        }
    }
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    go(&p, &t)
}

fn walk(
    m: &Matcher,
    dir: &Path,
    prefix: &str,
    out: &mut Vec<(String, PathBuf)>,
    excluded: &mut Vec<ExcludedEntry>,
) -> Result<()> {
    let read_dir = std::fs::read_dir(dir)
        .with_context(|| format!("ディレクトリが読めません: {}", dir.display()))?;
    for entry in read_dir {
        let entry = entry?;
        let path = entry.path();
        let file_name = entry.file_name();
        let lossy = file_name.to_string_lossy();
        let rel = if prefix.is_empty() {
            lossy.to_string()
        } else {
            format!("{prefix}/{lossy}")
        };
        if let Some((source, rule)) = m.exclusion(&rel, &lossy, &path) {
            if source == ExcludeSource::Output {
                excluded.push(ExcludedEntry {
                    path: rel,
                    source,
                    rule,
                });
            } else {
                list_excluded(&path, &rel, source, &rule, excluded);
            }
            continue;
        }
        if file_name.to_str().is_none() {
            bail!("ファイル名が UTF-8 ではありません（pak のキーにできません）: {rel}");
        }
        let file_type = entry
            .file_type()
            .with_context(|| format!("ファイル種別が取得できません: {rel}"))?;
        if file_type.is_symlink() {
            bail!(
                "シンボリックリンク/ジャンクションは pak に含められません（ゲームディレクトリ外を \
                 指す・循環する恐れがあります。実体を置くか --exclude で除外してください）: {rel}"
            );
        } else if file_type.is_dir() {
            walk(m, &path, &rel, out, excluded)?;
        } else if file_type.is_file() {
            out.push((rel, path));
        } else {
            bail!("通常のファイルでもディレクトリでもありません: {rel}");
        }
    }
    Ok(())
}

/// 除外された `path`（ファイルならそれ自身、ディレクトリなら配下のファイル）を報告用に列挙する。
/// 読めない箇所は黙って飛ばす（報告だけの処理で pack を失敗させない）。
fn list_excluded(
    path: &Path,
    rel: &str,
    source: ExcludeSource,
    rule: &str,
    excluded: &mut Vec<ExcludedEntry>,
) {
    let is_dir = std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir());
    if !is_dir {
        excluded.push(ExcludedEntry {
            path: rel.to_string(),
            source,
            rule: rule.to_string(),
        });
        return;
    }
    let Ok(read_dir) = std::fs::read_dir(path) else {
        return;
    };
    for entry in read_dir.flatten() {
        let child = format!("{rel}/{}", entry.file_name().to_string_lossy());
        list_excluded(&entry.path(), &child, source, rule, excluded);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TestRoot;

    fn write(root: &TestRoot, rel: &str, content: &[u8]) {
        root.write(rel, content);
    }

    #[test]
    fn pack_dir_roundtrips_and_excludes() {
        let root = TestRoot::new("pack_dir");
        write(&root, "game.json", br#"{"title":"t"}"#);
        write(&root, "scenario/first.ks", b"@title\nhello");
        write(&root, "secret/ignore_me.txt", b"should be excluded");

        let key = [1u8; 32];
        let (bytes, report) =
            pack_dir(root.path(), &key, &["secret".to_string()], true, true).unwrap();
        assert_eq!(report.entry_count, 2);

        let pak = noiria_core::pak::Pak::open(bytes, &key).unwrap();
        assert!(pak.exists("game.json"));
        assert!(pak.exists("scenario/first.ks"));
        assert!(!pak.exists("secret/ignore_me.txt"));
    }

    #[test]
    fn glob_patterns() {
        assert!(glob_match("*.txt", "a.txt"));
        assert!(!glob_match("*.txt", "dir/a.txt"), "* は / を跨がない");
        assert!(glob_match("**/*.txt", "dir/sub/a.txt"));
        assert!(glob_match("autotest/**", "autotest/x/y.txt"));
        assert!(glob_match("a?c", "abc") && !glob_match("a?c", "a/c"));
        assert!(glob_match("secret", "secret") && !glob_match("secret", "secret2"));
    }

    #[test]
    fn exclude_globs_match_names_and_paths() {
        let root = TestRoot::new("pack_glob");
        write(&root, "game.json", b"{}");
        write(&root, "a/notes.md", b"x");
        write(&root, "b/notes.md", b"x");
        write(&root, "autotest/one.txt", b"x");
        write(&root, "keep/one.txt", b"x");
        let mut opts = PackOptions::new(false, false);
        opts.exclude = vec!["*.md".into(), "autotest/".into(), "keep/two*".into()];
        let out = pack_dir_with(root.path(), &[0u8; 32], &opts).unwrap();
        let names: Vec<&str> = out.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(names, ["game.json", "keep/one.txt"]);
    }

    #[test]
    fn skip_paths_exclude_output_inside_game_dir_even_when_not_created_yet() {
        let root = TestRoot::new("pack_skip");
        write(&root, "game.json", b"{}");
        write(&root, "export/windows/game.pak", b"old pak");
        write(&root, "out.pak", b"old pak file");
        let mut opts = PackOptions::new(false, false);
        opts.skip_paths = vec![
            root.path().join("export"),
            root.path().join("out.pak"),
            root.path().join("not-yet").join("dir"),
        ];
        let out = pack_dir_with(root.path(), &[0u8; 32], &opts).unwrap();
        let names: Vec<&str> = out.entries.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(names, ["game.json"]);
    }

    #[test]
    fn default_excludes_can_be_disabled() {
        let root = TestRoot::new("pack_nodefault");
        write(&root, "game.json", b"{}");
        write(&root, ".hidden/x", b"x");
        write(&root, "Thumbs.db", b"x");
        let mut opts = PackOptions::new(false, false);
        opts.default_excludes = false;
        let out = pack_dir_with(root.path(), &[0u8; 32], &opts).unwrap();
        assert_eq!(out.entries.len(), 3);
    }

    #[test]
    fn duplicate_keys_differing_only_in_ascii_case_are_rejected() {
        let err =
            check_duplicate_keys(["assets/Room.png", "assets/room.png"].into_iter()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("Room.png") && msg.contains("room.png"));
        assert!(check_duplicate_keys(["a/b", "a/c", "a/b2"].into_iter()).is_ok());
    }

    #[test]
    fn entries_list_reports_paths_in_key_order() {
        let root = TestRoot::new("pack_entries");
        write(&root, "z.txt", b"1");
        write(&root, "a/b.txt", b"22");
        let out = pack_dir_with(root.path(), &[0u8; 32], &PackOptions::new(false, false)).unwrap();
        let listed: Vec<(&str, u64)> = out
            .entries
            .iter()
            .map(|e| (e.path.as_str(), e.plain_len))
            .collect();
        assert_eq!(listed, [("a/b.txt", 2), ("z.txt", 1)]);
    }

    /// WebP / NIMG の方が確実に小さくなる合成 PNG: グレーのノイズ。subtract-green で
    /// R・B の残差が 0 になるが、PNG（行フィルタ + DEFLATE）はチャンネル間の相関を使えない。
    fn compressible_png(w: u32, h: u32) -> Vec<u8> {
        let mut seed = 1u32;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for _ in 0..w * h {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let v = (seed >> 24) as u8;
            rgba.extend_from_slice(&[v, v, v, 255]);
        }
        noiria_core::codec::png::encode(w, h, &rgba)
    }

    #[test]
    fn pack_dir_converts_png_to_webp_when_smaller_and_engine_reads_it_back() {
        let root = TestRoot::new("pack_webp");
        write(&root, "game.json", br#"{"title":"t","id":"webp-test"}"#);
        let png_bytes = compressible_png(256, 256);
        write(&root, "assets/bg/room.png", &png_bytes);

        let key = noiria_core::pak::dev_key();
        let (pak_bytes, report) = pack_dir(root.path(), &key, &[], true, false).unwrap();
        assert_eq!(
            report.webp_converted_count, 1,
            "圧縮に適した PNG は WebP の方が小さくなるはず"
        );
        assert!(report.webp_bytes_saved > 0);

        // pak 内バイト列が実際に WebP (RIFF/WEBP) に差し替わっていること（拡張子は .png のまま）。
        let pak = noiria_core::pak::Pak::open(pak_bytes.clone(), &key).unwrap();
        let stored = pak.read("assets/bg/room.png").unwrap();
        assert_eq!(&stored[0..4], b"RIFF");
        assert_eq!(&stored[8..12], b"WEBP");
        assert!(
            stored.len() < png_bytes.len(),
            "pak 内サイズは元 PNG より小さいはず"
        );

        // エンジン側 (GameDir) がマジックバイト判定で正しく WebP をデコードし、
        // 元 PNG をデコードした結果とピクセルが完全一致すること。
        let out = TestRoot::new("pack_webp_out");
        let pak_path = out.write("game.pak", &pak_bytes);
        let (game_dir, _config) = noiria_core::assets::GameDir::open(&pak_path).unwrap();
        let (w, h, rgba) = game_dir.load_image_rgba("assets/bg/room.png").unwrap();
        let original = noiria_core::codec::png::decode(&png_bytes).unwrap();
        assert_eq!((w, h), (original.width, original.height));
        assert_eq!(rgba, original.rgba);
    }

    #[test]
    fn pack_dir_no_webp_keeps_original_png_bytes() {
        let root = TestRoot::new("pack_no_webp");
        write(&root, "game.json", br#"{"title":"t","id":"no-webp-test"}"#);
        let png_bytes = compressible_png(256, 256);
        write(&root, "assets/bg/room.png", &png_bytes);

        let key = [3u8; 32];
        let (pak_bytes, report) = pack_dir(root.path(), &key, &[], false, false).unwrap();
        assert_eq!(report.webp_converted_count, 0);
        assert_eq!(report.webp_bytes_saved, 0);

        let pak = noiria_core::pak::Pak::open(pak_bytes, &key).unwrap();
        let stored = pak.read("assets/bg/room.png").unwrap();
        assert_eq!(
            stored, png_bytes,
            "--no-webp 相当時は元 PNG バイト列のまま格納されるはず"
        );
    }

    #[test]
    fn webp_encoder_that_does_not_roundtrip_falls_back_to_png_with_warning() {
        let root = TestRoot::new("pack_webp_bad_enc");
        write(&root, "game.json", b"{}");
        let png_bytes = compressible_png(64, 64);
        write(&root, "room.png", &png_bytes);

        // 画素を 1 つ壊した（= デコーダと食い違う）WebP を返すエンコーダ。
        let corrupting = Encoders {
            webp: |w, h, rgba, effort| {
                let mut bad = rgba.to_vec();
                bad[0] ^= 1;
                webp_fast::encode(w, h, &bad, effort)
            },
            ..Encoders::default()
        };
        let key = [4u8; 32];
        let out = pack_with_encoders(
            root.path(),
            &key,
            &PackOptions::new(true, false),
            &corrupting,
        )
        .unwrap();
        assert_eq!(out.report.webp_converted_count, 0);
        assert!(out.warnings.iter().any(|w| w.contains("room.png")));
        let pak = noiria_core::pak::Pak::open(out.pak, &key).unwrap();
        assert_eq!(pak.read("room.png").unwrap(), png_bytes);
    }

    /// wav.rs のテストと同型の最小 WAV バイト列組み立てヘルパー（16bit PCM 固定）。
    fn build_wav16(channels: u16, rate: u32, body: &[u8]) -> Vec<u8> {
        let block_align = channels * 2;
        let mut v = Vec::new();
        v.extend_from_slice(b"RIFF");
        v.extend_from_slice(&(36 + body.len() as u32).to_le_bytes());
        v.extend_from_slice(b"WAVE");
        v.extend_from_slice(b"fmt ");
        v.extend_from_slice(&16u32.to_le_bytes());
        v.extend_from_slice(&1u16.to_le_bytes()); // PCM
        v.extend_from_slice(&channels.to_le_bytes());
        v.extend_from_slice(&rate.to_le_bytes());
        v.extend_from_slice(&(rate * block_align as u32).to_le_bytes());
        v.extend_from_slice(&block_align.to_le_bytes());
        v.extend_from_slice(&16u16.to_le_bytes());
        v.extend_from_slice(b"data");
        v.extend_from_slice(&(body.len() as u32).to_le_bytes());
        v.extend_from_slice(body);
        v
    }

    /// 圧縮に適した WAV（無音）を作る: 16bit mono 4 秒ぶん。
    fn compressible_wav() -> Vec<u8> {
        let body = vec![0u8; 44100 * 2 * 4];
        build_wav16(1, 44100, &body)
    }

    #[test]
    fn pack_dir_converts_wav_to_flac_when_smaller_and_engine_reads_it_back() {
        let root = TestRoot::new("pack_flac");
        write(&root, "game.json", br#"{"title":"t","id":"flac-test"}"#);
        let wav_bytes = compressible_wav();
        write(&root, "assets/bgm/main.wav", &wav_bytes);

        let key = noiria_core::pak::dev_key();
        let (pak_bytes, report) = pack_dir(root.path(), &key, &[], false, true).unwrap();
        assert_eq!(
            report.flac_converted_count, 1,
            "無音 WAV は wav-flac の方が確実に小さくなるはず"
        );
        assert!(report.flac_bytes_saved > 0);

        let pak = noiria_core::pak::Pak::open(pak_bytes.clone(), &key).unwrap();
        assert_eq!(
            pak.codec_of("assets/bgm/main.wav"),
            Some(noiria_core::pak::CODEC_WAV_FLAC)
        );
        // read_bytes（エンジンが実際に使う API）は常に元 WAV バイト列を完全復元する。
        let stored = pak.read("assets/bgm/main.wav").unwrap();
        assert_eq!(
            stored, wav_bytes,
            "pak 経由の読込結果は元 WAV バイト列と完全一致するはず"
        );

        let out = TestRoot::new("pack_flac_out");
        let pak_path = out.write("game.pak", &pak_bytes);
        let (game_dir, _config) = noiria_core::assets::GameDir::open(&pak_path).unwrap();
        assert_eq!(
            game_dir.read_bytes("assets/bgm/main.wav").unwrap(),
            wav_bytes
        );
    }

    #[test]
    fn pack_dir_no_flac_keeps_wav_uncompressed_by_flac() {
        let root = TestRoot::new("pack_no_flac");
        write(&root, "game.json", br#"{"title":"t","id":"no-flac-test"}"#);
        let wav_bytes = compressible_wav();
        write(&root, "assets/bgm/main.wav", &wav_bytes);

        let key = [5u8; 32];
        let (pak_bytes, report) = pack_dir(root.path(), &key, &[], false, false).unwrap();
        assert_eq!(report.flac_converted_count, 0);
        assert_eq!(report.flac_bytes_saved, 0);

        let pak = noiria_core::pak::Pak::open(pak_bytes, &key).unwrap();
        assert_ne!(
            pak.codec_of("assets/bgm/main.wav"),
            Some(noiria_core::pak::CODEC_WAV_FLAC)
        );
        assert_eq!(pak.read("assets/bgm/main.wav").unwrap(), wav_bytes);
    }

    #[test]
    fn flac_encoder_that_does_not_roundtrip_falls_back_with_warning() {
        let root = TestRoot::new("pack_flac_bad_enc");
        write(&root, "game.json", b"{}");
        let wav_bytes = compressible_wav();
        write(&root, "bgm/main.wav", &wav_bytes);

        // 有効な wav-flac だが元と別の WAV にデコードされる（= 可逆でない）エンコーダ。
        let lossy = Encoders {
            flac: |wav| {
                let mut other = wav.to_vec();
                let last = other.len() - 1;
                other[last] ^= 1;
                crate::flac_enc::try_encode(&other)
            },
            ..Encoders::default()
        };
        let key = [6u8; 32];
        let out =
            pack_with_encoders(root.path(), &key, &PackOptions::new(false, true), &lossy).unwrap();
        assert_eq!(out.report.flac_converted_count, 0);
        assert!(out.warnings.iter().any(|w| w.contains("main.wav")));
        assert!(out.entries.iter().all(|e| e.conversion.is_none()));
        let pak = noiria_core::pak::Pak::open(out.pak, &key).unwrap();
        assert_ne!(
            pak.codec_of("bgm/main.wav"),
            Some(noiria_core::pak::CODEC_WAV_FLAC)
        );
        assert_eq!(pak.read("bgm/main.wav").unwrap(), wav_bytes);
    }

    fn preset(p: Preset) -> PackOptions {
        PackOptions::with_compression(Compression {
            preset: p,
            ..Compression::default()
        })
    }

    /// 写真に近い（なめらかな勾配 + 弱いノイズ）画像。
    fn photo_rgba(w: u32, h: u32, alpha: u8) -> Vec<u8> {
        let mut seed = 7u32;
        let mut v = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let n = seed >> 28;
                v.extend_from_slice(&[
                    ((x * 255 / w) + n).min(255) as u8,
                    ((y * 255 / h) + n).min(255) as u8,
                    (((x + y) * 127 / (w + h)) + 60 + n) as u8,
                    alpha,
                ]);
            }
        }
        v
    }

    /// `GameDir` は開発用鍵で開くので、`pak` は `pak::dev_key()` で作っておく。
    fn load(pak: &[u8], rel: &str) -> (u32, u32, Vec<u8>) {
        let out = TestRoot::new("pack_load");
        let path = out.write("game.pak", pak);
        let (dir, _) = noiria_core::assets::GameDir::open(&path).unwrap();
        dir.load_image_rgba(rel).unwrap()
    }

    fn conversion<'a>(out: &'a PackOutput, path: &str) -> Option<&'a str> {
        out.entries
            .iter()
            .find(|e| e.path == path)
            .unwrap()
            .conversion
    }

    #[test]
    fn lossless_preset_converts_png_bit_exactly_and_defaults_to_npk2() {
        let root = TestRoot::new("pack_lossless");
        write(&root, "game.json", br#"{"title":"t","id":"t"}"#);
        let png = compressible_png(256, 256);
        write(&root, "bg/room.png", &png);
        let key = noiria_core::pak::dev_key();
        let out = pack_dir_with(root.path(), &key, &preset(Preset::Lossless)).unwrap();
        assert_eq!(&out.pak[..4], b"NPK2");
        let label = conversion(&out, "bg/room.png").unwrap();
        assert!(label == "nimg" || label == "webp", "{label}");
        let original = noiria_core::codec::png::decode(&png).unwrap();
        assert_eq!(load(&out.pak, "bg/room.png").2, original.rgba);

        let mut npk1 = preset(Preset::Lossless);
        npk1.compression.format = PakFormat::Npk1;
        let out = pack_dir_with(root.path(), &key, &npk1).unwrap();
        assert_eq!(&out.pak[..4], b"NPK1");
        assert_eq!(load(&out.pak, "bg/room.png").2, original.rgba);
    }

    #[test]
    fn no_nimg_uses_webp_and_conversions_are_reported() {
        let root = TestRoot::new("pack_no_nimg");
        write(&root, "game.json", b"{}");
        write(&root, "a.png", &compressible_png(128, 128));
        let mut opts = preset(Preset::Lossless);
        opts.compression.nimg = false;
        let out = pack_dir_with(root.path(), &[0u8; 32], &opts).unwrap();
        assert_eq!(conversion(&out, "a.png"), Some("webp"));
        assert_eq!(out.report.webp_converted_count, 1);
        let summary = conversion_summary(&out.entries);
        assert_eq!(summary.len(), 1);
        assert!(
            summary[0].starts_with("webp 変換: 1 件, 削減 "),
            "{summary:?}"
        );
    }

    #[test]
    fn near_lossless_presets_never_touch_rule_masks_or_the_icon() {
        let root = TestRoot::new("pack_balanced");
        write(&root, "game.json", br#"{"title":"t","id":"t"}"#);
        let rgba = photo_rgba(96, 64, 255);
        let png = noiria_core::codec::png::encode(96, 64, &rgba);
        for rel in [
            "bg/room.png",
            "rule/wipe.png",
            "icon.png",
            "ui/Rule/mask.png",
        ] {
            write(&root, rel, &png);
        }
        let key = noiria_core::pak::dev_key();
        for p in [Preset::Balanced, Preset::Compact] {
            let out = pack_dir_with(root.path(), &key, &preset(p)).unwrap();
            for rel in ["rule/wipe.png", "icon.png", "ui/Rule/mask.png"] {
                assert!(
                    matches!(conversion(&out, rel), Some("nimg" | "webp")),
                    "{p:?} {rel}: {:?}",
                    conversion(&out, rel)
                );
                assert_eq!(load(&out.pak, rel).2, rgba, "{p:?} {rel}");
            }
            let room = load(&out.pak, "bg/room.png").2;
            match conversion(&out, "bg/room.png") {
                Some("nimg (grid±1)" | "webp (grid±1)") => {
                    for (a, b) in rgba.iter().zip(&room) {
                        assert!(a.abs_diff(*b) <= 1);
                    }
                }
                Some("jpeg") => assert_eq!(p, Preset::Compact),
                other => panic!("{p:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn compact_uses_jpeg_only_for_opaque_images() {
        let root = TestRoot::new("pack_compact");
        write(&root, "game.json", br#"{"title":"t","id":"t"}"#);
        let (w, h) = (128, 96);
        write(
            &root,
            "bg/opaque.png",
            &noiria_core::codec::png::encode(w, h, &photo_rgba(w, h, 255)),
        );
        write(
            &root,
            "ch/translucent.png",
            &noiria_core::codec::png::encode(w, h, &photo_rgba(w, h, 254)),
        );
        let key = noiria_core::pak::dev_key();
        let out = pack_dir_with(root.path(), &key, &preset(Preset::Compact)).unwrap();
        assert_eq!(conversion(&out, "bg/opaque.png"), Some("jpeg"));
        assert_ne!(conversion(&out, "ch/translucent.png"), Some("jpeg"));
        let (dw, dh, _) = load(&out.pak, "bg/opaque.png");
        assert_eq!((dw, dh), (w, h));
        let out = pack_dir_with(root.path(), &key, &preset(Preset::Balanced)).unwrap();
        assert_ne!(conversion(&out, "bg/opaque.png"), Some("jpeg"));
    }

    const OGG_VECTOR: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../noiria-core/tests/vectors_audio/mono1_a_boy2.ogg"
    );

    /// `OGG_VECTOR` と同じチャンネル数・レートで、可逆圧縮しにくい `seconds` 秒の WAV。
    fn noise_wav_like_vector(seconds: f32) -> Vec<u8> {
        let v = noiria_core::codec::vorbis::decode(&std::fs::read(OGG_VECTOR).unwrap()).unwrap();
        let samples = (v.sample_rate as f32 * seconds) as usize * v.channels as usize;
        let mut seed = 3u32;
        let body: Vec<u8> = (0..samples)
            .flat_map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                ((seed >> 16) as i16).to_le_bytes()
            })
            .collect();
        build_wav16(v.channels, v.sample_rate, &body)
    }

    #[test]
    fn balanced_stores_long_wav_as_ogg_and_keeps_short_or_lossless_ones() {
        let root = TestRoot::new("pack_ogg");
        write(&root, "game.json", b"{}");
        write(&root, "bgm/long.wav", &noise_wav_like_vector(1.5));
        write(&root, "se/short.wav", &noise_wav_like_vector(0.5));
        write(
            &root,
            "bgm/silent.wav",
            &build_wav16(1, 44100, &vec![0; 44100 * 2 * 3]),
        );
        let fake = Encoders {
            ogg: |_, _| std::fs::read(OGG_VECTOR).ok(),
            ..Encoders::default()
        };
        let key = [11u8; 32];
        let out = pack_with_encoders(root.path(), &key, &preset(Preset::Balanced), &fake).unwrap();
        assert_eq!(conversion(&out, "bgm/long.wav"), Some("ogg"));
        let disk: u64 = out.entries.iter().map(|e| e.plain_len).sum();
        assert_eq!(out.report.total_plain_len, disk, "元サイズは変換前の合計");
        assert_ne!(conversion(&out, "se/short.wav"), Some("ogg"));
        // 無音は wav-flac の方が小さい（OGG は候補のまま捨てられる）。
        assert_eq!(conversion(&out, "bgm/silent.wav"), Some("wav-flac"));
        let pak = noiria_core::pak::Pak::open(out.pak, &key).unwrap();
        assert_eq!(
            pak.read("bgm/long.wav").unwrap(),
            std::fs::read(OGG_VECTOR).unwrap()
        );

        let out = pack_with_encoders(root.path(), &key, &preset(Preset::Lossless), &fake).unwrap();
        assert!(out.entries.iter().all(|e| e.conversion != Some("ogg")));
        let mut off = preset(Preset::Compact);
        off.compression.audio_ogg = false;
        let out = pack_with_encoders(root.path(), &key, &off, &fake).unwrap();
        assert!(out.entries.iter().all(|e| e.conversion != Some("ogg")));
    }

    #[test]
    fn ogg_that_the_engine_cannot_decode_is_rejected_with_warning() {
        let root = TestRoot::new("pack_bad_ogg");
        write(&root, "game.json", b"{}");
        write(&root, "bgm/long.wav", &noise_wav_like_vector(1.5));
        let garbage = Encoders {
            ogg: |_, _| Some(b"OggS not really".to_vec()),
            ..Encoders::default()
        };
        let out = pack_with_encoders(root.path(), &[0u8; 32], &preset(Preset::Compact), &garbage)
            .unwrap();
        assert_ne!(conversion(&out, "bgm/long.wav"), Some("ogg"));
        assert!(out.warnings.iter().any(|w| w.contains("bgm/long.wav")));
    }

    #[test]
    fn ffmpeg_vorbis_output_is_decodable_and_deterministic_when_available() {
        let rate = 22050u32;
        let body: Vec<u8> = (0..rate * 2)
            .flat_map(|i| {
                let t = i as f32 / rate as f32;
                (((t * 440.0 * std::f32::consts::TAU).sin() * 8000.0) as i16).to_le_bytes()
            })
            .collect();
        let wav = build_wav16(1, rate, &body);
        let Some(ogg) = ffmpeg_vorbis(&wav, 6) else {
            eprintln!("ffmpeg (libvorbis) が無いため省略");
            return;
        };
        let v = noiria_core::codec::vorbis::decode(&ogg).unwrap();
        assert_eq!((v.channels, v.sample_rate), (1, rate));
        assert_eq!(ffmpeg_vorbis(&wav, 6), Some(ogg));
    }

    #[test]
    fn fonts_are_subset_to_the_text_actually_used() {
        use crate::font_subset::tests::{EMOJI, sample_font};
        let root = TestRoot::new("pack_font");
        write(&root, "game.json", b"{}");
        write(&root, "scenario/a.ks", "こんにちは A".as_bytes());
        let font = sample_font();
        write(&root, "fonts/test.ttf", &font);
        let key = [12u8; 32];
        let glyph = |out: &PackOutput, c: char| {
            let pak = noiria_core::pak::Pak::open(out.pak.clone(), &key).unwrap();
            let f = noiria_core::font::Font::from_bytes(pak.read("fonts/test.ttf").unwrap(), 0)
                .unwrap();
            f.glyph_id(c)
        };

        let out = pack_dir_with(root.path(), &key, &preset(Preset::Lossless)).unwrap();
        assert_eq!(conversion(&out, "fonts/test.ttf"), Some("font-subset"));
        assert!(glyph(&out, 'A').is_some() && glyph(&out, 'E').is_some());
        assert_eq!(
            glyph(&out, EMOJI),
            None,
            "テキストに無い BMP 外の文字は落とす"
        );

        let mut opts = preset(Preset::Lossless);
        opts.compression.font_extra_chars = EMOJI.to_string();
        let out = pack_dir_with(root.path(), &key, &opts).unwrap();
        assert!(glyph(&out, EMOJI).is_some());

        opts.compression.font_subset = font_subset::Mode::Off;
        let out = pack_dir_with(root.path(), &key, &opts).unwrap();
        assert_eq!(conversion(&out, "fonts/test.ttf"), None);
        let pak = noiria_core::pak::Pak::open(out.pak, &key).unwrap();
        assert_eq!(pak.read("fonts/test.ttf").unwrap(), font);
    }

    #[test]
    fn broken_fonts_are_stored_as_is_with_a_warning() {
        let root = TestRoot::new("pack_bad_font");
        write(&root, "game.json", b"{}");
        write(&root, "fonts/broken.ttf", b"\0\x01\0\0 not a font");
        let out = pack_dir_with(root.path(), &[0u8; 32], &preset(Preset::Lossless)).unwrap();
        assert_eq!(conversion(&out, "fonts/broken.ttf"), None);
        assert!(out.warnings.iter().any(|w| w.contains("fonts/broken.ttf")));
    }

    #[test]
    fn output_does_not_depend_on_thread_scheduling() {
        let root = TestRoot::new("pack_deterministic");
        write(&root, "game.json", b"{}");
        for i in 0..12 {
            write(
                &root,
                &format!("bg/{i}.png"),
                &noiria_core::codec::png::encode(40 + i, 30, &photo_rgba(40 + i, 30, 255)),
            );
        }
        let a = pack_dir_with(root.path(), &[1u8; 32], &preset(Preset::Compact)).unwrap();
        let b = pack_dir_with(root.path(), &[1u8; 32], &preset(Preset::Compact)).unwrap();
        assert_eq!(a.pak, b.pak);
    }

    #[test]
    fn cli_accepts_both_flag_value_forms_and_rejects_bad_values() {
        let parse = |args: &[&str]| -> Result<CommonPackCli> {
            let argv: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            let mut cli = CommonPackCli::default();
            let mut i = 0;
            while i < argv.len() {
                anyhow::ensure!(cli.try_consume(&argv, &mut i)?, "unknown: {}", argv[i]);
                i += 1;
            }
            Ok(cli)
        };
        let cli = parse(&[
            "--preset=compact",
            "--pak-format",
            "npk1",
            "--near-lossless=2",
            "--strip-invisible-rgb",
            "--font-subset=used",
            "--font-extra-chars",
            "♪",
            "--webp-effort=high",
            "--jpeg-quality",
            "80",
            "--jpeg-dri=off",
            "--audio-ogg=off",
            "--no-nimg",
            "--no-webp",
            "--no-flac",
            "--game=g",
        ])
        .unwrap();
        let c = &cli.compression;
        assert_eq!(c.preset, Preset::Compact);
        assert_eq!(c.format, PakFormat::Npk1);
        assert_eq!(c.near_lossless, Some(2));
        assert_eq!(c.effective_near_lossless(), 2);
        assert!(c.strip_invisible_rgb);
        assert_eq!(c.font_subset, font_subset::Mode::Used);
        assert_eq!(c.font_extra_chars, "♪");
        assert_eq!(c.webp_effort, Effort::High);
        assert_eq!(c.jpeg_quality, 80);
        assert!(!c.jpeg_dri);
        assert!(!c.audio_ogg && !c.nimg && !c.webp && !c.flac);
        assert_eq!(cli.game.as_deref(), Some(Path::new("g")));

        let d = CommonPackCli::default().compression;
        assert_eq!(
            (d.preset, d.format, d.font_subset, d.jpeg_quality),
            (
                Preset::Lossless,
                PakFormat::Npk2,
                font_subset::Mode::Safe,
                92
            )
        );
        assert!(d.nimg && d.webp && d.flac && d.audio_ogg && d.jpeg_dri);
        assert_eq!(d.near_lossless, None);
        assert_eq!(d.effective_near_lossless(), 0);
        assert!(!d.strip_invisible_rgb && !d.effective_strip_invisible_rgb());

        for bad in [
            &["--preset", "max"][..],
            &["--near-lossless", "3"],
            &["--near-lossless=abc"],
            &["--font-subset=minimal"],
            &["--jpeg-quality=0"],
            &["--jpeg-quality", "101"],
            &["--jpeg-dri=on"],
            &["--pak-format"],
            &["--no-webp=1"],
            &["--strip-invisible-rgb=1"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }

    fn game_json_with_pack(pack: &str) -> String {
        format!(r#"{{"title":"t","id":"t","main":"main.ts","pack":{pack}}}"#)
    }

    fn names(out: &PackOutput) -> Vec<&str> {
        out.entries.iter().map(|e| e.path.as_str()).collect()
    }

    #[test]
    fn game_json_pack_exclude_is_applied_and_reported_with_its_rule() {
        let root = TestRoot::new("pack_project");
        write(
            &root,
            "game.json",
            game_json_with_pack(r#"{"exclude":["autotest/**"]}"#).as_bytes(),
        );
        write(&root, "main.ts", b"x");
        write(&root, "autotest/a.txt", b"x");
        write(&root, "autotest/sub/b.txt", b"x");
        let out = pack_dir_with(root.path(), &[0u8; 32], &PackOptions::new(false, false)).unwrap();
        assert_eq!(names(&out), ["game.json", "main.ts"]);
        let ex: Vec<String> = out.excluded.iter().map(|e| e.describe()).collect();
        assert_eq!(
            ex,
            [
                "autotest/a.txt  (project: autotest/**)",
                "autotest/sub/b.txt  (project: autotest/**)"
            ]
        );
        assert_eq!(
            excluded_summary(&out.excluded),
            "除外 2 件（default 0 / project 2 / cli 0 / output 0）"
        );
    }

    #[test]
    fn project_cli_and_default_excludes_are_unioned_and_each_can_be_switched_off() {
        let root = TestRoot::new("pack_union");
        write(
            &root,
            "game.json",
            game_json_with_pack(r#"{"exclude":["*.md"]}"#).as_bytes(),
        );
        write(&root, "main.ts", b"x");
        write(&root, "notes.md", b"x");
        write(&root, "draft.txt", b"x");
        write(&root, "Thumbs.db", b"x");
        let mut opts = PackOptions::new(false, false);
        opts.exclude = vec!["draft.txt".into()];
        let out = pack_dir_with(root.path(), &[0u8; 32], &opts).unwrap();
        assert_eq!(names(&out), ["game.json", "main.ts"]);
        assert_eq!(
            excluded_summary(&out.excluded),
            "除外 3 件（default 1 / project 1 / cli 1 / output 0）"
        );

        // --no-default-excludes は既定だけを切る（game.json の指定は有効のまま）。
        opts.default_excludes = false;
        let out = pack_dir_with(root.path(), &[0u8; 32], &opts).unwrap();
        assert_eq!(names(&out), ["Thumbs.db", "game.json", "main.ts"]);

        // --no-project-excludes は game.json の指定だけを切る。
        opts.default_excludes = true;
        opts.project_excludes = false;
        let out = pack_dir_with(root.path(), &[0u8; 32], &opts).unwrap();
        assert_eq!(names(&out), ["game.json", "main.ts", "notes.md"]);
    }

    #[test]
    fn malformed_pack_settings_name_the_offending_part() {
        for (pack, needle) in [
            (r#"[]"#, "pack はオブジェクト"),
            (r#"{"exclude":"autotest"}"#, "pack.exclude は文字列の配列"),
            (r#"{"exclude":["ok", 3]}"#, "pack.exclude[1] は文字列"),
        ] {
            let root = TestRoot::new("pack_bad_type");
            write(&root, "game.json", game_json_with_pack(pack).as_bytes());
            let err = pack_dir_with(root.path(), &[0u8; 32], &PackOptions::new(false, false))
                .err()
                .expect("不正な型は error");
            assert!(format!("{err:#}").contains(needle), "{pack}: {err:#}");

            // --no-project-excludes なら pack 設定は読まないので通る。
            let mut opts = PackOptions::new(false, false);
            opts.project_excludes = false;
            pack_dir_with(root.path(), &[0u8; 32], &opts).unwrap();
        }
    }

    #[test]
    fn game_json_and_main_cannot_be_excluded() {
        let root = TestRoot::new("pack_protected");
        write(
            &root,
            "game.json",
            game_json_with_pack(r#"{"exclude":["*.json"]}"#).as_bytes(),
        );
        write(&root, "main.ts", b"x");
        let err = pack_dir_with(root.path(), &[0u8; 32], &PackOptions::new(false, false))
            .err()
            .expect("game.json の除外は error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("game.json") && msg.contains("project: *.json"),
            "{msg}"
        );

        // CLI の --exclude でも同じ。main（game.json の "main" が指すファイル）も保護。
        let root = TestRoot::new("pack_protected_main");
        write(&root, "game.json", game_json_with_pack("{}").as_bytes());
        write(&root, "main.ts", b"x");
        let mut opts = PackOptions::new(false, false);
        opts.exclude = vec!["main.ts".into()];
        let err = pack_dir_with(root.path(), &[0u8; 32], &opts)
            .err()
            .expect("main の除外は error");
        assert!(format!("{err:#}").contains("main"), "{err:#}");

        // ディレクトリ配下の main も、ディレクトリごと除外されれば error。
        let root = TestRoot::new("pack_protected_main_dir");
        write(
            &root,
            "game.json",
            br#"{"title":"t","id":"t","main":"src/main.ts"}"#,
        );
        write(&root, "src/main.ts", b"x");
        let mut opts = PackOptions::new(false, false);
        opts.exclude = vec!["src".into()];
        assert!(pack_dir_with(root.path(), &[0u8; 32], &opts).is_err());

        // main が実在しないディレクトリでは検査しない（従来どおり pack できる）。
        let root = TestRoot::new("pack_no_main_file");
        write(&root, "game.json", game_json_with_pack("{}").as_bytes());
        write(&root, "a.txt", b"x");
        pack_dir_with(root.path(), &[0u8; 32], &PackOptions::new(false, false)).unwrap();
    }

    #[test]
    fn engine_game_config_ignores_the_pack_field() {
        let cfg: noiria_core::assets::GameConfig =
            serde_json::from_str(&game_json_with_pack(r#"{"exclude":["autotest/**"]}"#)).unwrap();
        assert_eq!(cfg.main, "main.ts");
    }

    #[test]
    fn near_lossless_level_two_and_strip_invisible_rgb_work_and_protect_rules() {
        let root = TestRoot::new("pack_nl2_strip");
        write(&root, "game.json", br#"{"title":"t","id":"t"}"#);
        let (w, h) = (96u32, 64u32);
        let mut sprite = photo_rgba(w, h, 255);
        // 半分の画素を α=0・非ゼロ RGB ゴミにする。
        for (i, px) in sprite.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            if i % 2 == 0 {
                px[3] = 0;
            }
        }
        let png = noiria_core::codec::png::encode(w, h, &sprite);
        write(&root, "fg/sprite.png", &png);
        write(&root, "rule/wipe.png", &png);
        let key = noiria_core::pak::dev_key();

        // lossless 既定では α=0 の RGB も含めて完全再現。
        let out_ll = pack_dir_with(root.path(), &key, &preset(Preset::Lossless)).unwrap();
        assert_eq!(load(&out_ll.pak, "fg/sprite.png").2, sprite);

        // lossless + --strip-invisible-rgb: α=0 のみ RGB=0、可視画素は完全一致、rule/ は無変更。
        let mut strip_opts = preset(Preset::Lossless);
        strip_opts.compression.strip_invisible_rgb = true;
        let out_strip = pack_dir_with(root.path(), &key, &strip_opts).unwrap();
        assert!(
            matches!(
                conversion(&out_strip, "fg/sprite.png"),
                Some("nimg (strip-rgb)" | "webp (strip-rgb)")
            ),
            "{:?}",
            conversion(&out_strip, "fg/sprite.png")
        );
        let back_strip = load(&out_strip.pak, "fg/sprite.png").2;
        for (orig, dec) in sprite
            .as_chunks::<4>()
            .0
            .iter()
            .zip(back_strip.as_chunks::<4>().0)
        {
            assert_eq!(orig[3], dec[3]);
            if orig[3] == 0 {
                assert_eq!(&dec[..3], &[0, 0, 0]);
            } else {
                assert_eq!(&orig[..3], &dec[..3]);
            }
        }
        assert_eq!(load(&out_strip.pak, "rule/wipe.png").2, sprite);

        // balanced + --near-lossless 2: grid±2（最大誤差 2・α 誤差 0）、rule/ は無変更。
        let mut nl2_opts = preset(Preset::Balanced);
        nl2_opts.compression.near_lossless = Some(2);
        let out_nl2 = pack_dir_with(root.path(), &key, &nl2_opts).unwrap();
        assert!(
            matches!(
                conversion(&out_nl2, "fg/sprite.png"),
                Some("nimg (grid±2)" | "webp (grid±2)")
            ),
            "{:?}",
            conversion(&out_nl2, "fg/sprite.png")
        );
        let back_nl2 = load(&out_nl2.pak, "fg/sprite.png").2;
        for (orig, dec) in sprite
            .as_chunks::<4>()
            .0
            .iter()
            .zip(back_nl2.as_chunks::<4>().0)
        {
            assert_eq!(orig[3], dec[3]);
            if orig[3] == 0 {
                assert_eq!(&dec[..3], &[0, 0, 0]);
            } else {
                for c in 0..3 {
                    assert!(orig[c].abs_diff(dec[c]) <= 2);
                }
            }
        }
        assert_eq!(load(&out_nl2.pak, "rule/wipe.png").2, sprite);
    }

    #[test]
    fn exact_duplicate_entries_are_deduplicated_for_both_npk2_and_npk1() {
        use std::io::{Read, Seek, SeekFrom};

        let root = TestRoot::new("pack_dedup");
        write(&root, "game.json", br#"{"title":"t","id":"t"}"#);
        let png = compressible_png(128, 128);
        write(&root, "bg/a.png", &png);
        write(&root, "bg/b.png", &png);
        write(&root, "bg/c.png", &png);
        let script = "同じシナリオ本文\n".repeat(400);
        write(&root, "scenario/x.ks", script.as_bytes());
        write(&root, "scenario/y.ks", script.as_bytes());
        let wav = compressible_wav();
        write(&root, "bgm/a.wav", &wav);
        write(&root, "bgm/b.wav", &wav);

        let key = [42u8; 32];
        for format in [PakFormat::Npk2, PakFormat::Npk1] {
            let mut opts = preset(Preset::Lossless);
            opts.compression.format = format;
            let out = pack_dir_with(root.path(), &key, &opts).unwrap();
            assert_eq!(out.dedup_count, 4, "{format:?}: 重複 4 件を排除するはず");
            assert!(out.dedup_bytes_saved > 0);
            assert_eq!(out.report.entry_count, 8);

            let pak = noiria_core::pak::Pak::open(out.pak.clone(), &key).unwrap();
            assert_eq!(pak.format(), format);
            let pa = pak.read("bg/a.png").unwrap();
            assert_eq!(pak.read("bg/b.png").unwrap(), pa);
            assert_eq!(pak.read("bg/c.png").unwrap(), pa);
            assert_eq!(pak.read("scenario/x.ks").unwrap(), script.as_bytes());
            assert_eq!(pak.read("scenario/y.ks").unwrap(), script.as_bytes());
            assert_eq!(pak.read("bgm/a.wav").unwrap(), wav);
            assert_eq!(pak.read("bgm/b.wav").unwrap(), wav);
            assert_eq!(
                pak.codec_of("bgm/b.wav"),
                Some(noiria_core::pak::CODEC_WAV_FLAC)
            );

            // CODEC_STORED の重複エントリで PakEntryReader のシーク読込も独立に動くこと。
            let mut ra = pak.entry_reader("bg/a.png").unwrap();
            let mut rb = pak.entry_reader("bg/b.png").unwrap();
            ra.seek(SeekFrom::Start(17)).unwrap();
            rb.seek(SeekFrom::Start(17)).unwrap();
            let (mut ba, mut bb) = (vec![0u8; 64], vec![0u8; 64]);
            ra.read_exact(&mut ba).unwrap();
            rb.read_exact(&mut bb).unwrap();
            assert_eq!(ba, &pa[17..81]);
            assert_eq!(bb, &pa[17..81]);
        }
    }

    #[test]
    fn category_summary_groups_images_fonts_audio_and_other() {
        let entries = vec![
            PackedEntry {
                path: "bg/a.png".into(),
                plain_len: 1000,
                packed_len: 400,
                conversion: Some("nimg"),
            },
            PackedEntry {
                path: "fonts/main.ttf".into(),
                plain_len: 2000,
                packed_len: 200,
                conversion: Some("font-subset"),
            },
            PackedEntry {
                path: "bgm/a.wav".into(),
                plain_len: 4000,
                packed_len: 1000,
                conversion: Some("ogg"),
            },
            PackedEntry {
                path: "game.json".into(),
                plain_len: 100,
                packed_len: 100,
                conversion: None,
            },
        ];
        let lines = category_summary(&entries);
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains("画像: 1 件") && lines[0].contains("-60.0%"));
        assert!(lines[1].contains("フォント: 1 件") && lines[1].contains("-90.0%"));
        assert!(lines[2].contains("音声: 1 件") && lines[2].contains("-75.0%"));
        assert!(lines[3].contains("その他: 1 件") && lines[3].contains("(0.0%)"));
    }
}

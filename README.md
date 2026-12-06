# Noiria

**TypeScript で動くノベルゲームエンジン。** コアは Rust 製（MIT ライセンス）で、KAG 風のタグシナリオ（`.ks`）と TypeScript でゲームを書き、単体の実行ファイルとして配布できる。

- 公式サイト / Markdown Wiki: <https://chanyavrc.github.io/noiria-site/>（ソース: [ChanyaVRC/noiria-site](https://github.com/ChanyaVRC/noiria-site)）
- リポジトリ: <https://github.com/ChanyaVRC/noiria>
- ビルド済みバイナリ: [GitHub Releases](https://github.com/ChanyaVRC/noiria/releases)（Windows `.zip` / Linux `.tar.gz` + `SHA256SUMS.txt`）
- 同梱の独立クレート:
  [`tsint`](https://crates.io/crates/tsint)（自作 TypeScript インタプリタ。[GitHub](https://github.com/ChanyaVRC/tsint) / [Docs](https://chanyavrc.github.io/tsint/)）、
  [`vp9dec`](https://crates.io/crates/vp9dec)（自作 VP9 デコーダ。[GitHub](https://github.com/ChanyaVRC/vp9dec) / [Docs](https://chanyavrc.github.io/vp9dec/)）

## 主な特徴

- **純 Rust・単体で動く配布物**: ウィンドウ（Win32 / X11）、音声出力（WASAPI / ALSA）、描画合成、フォント、画像・音声・動画のデコーダまで自作。配布物は実行ファイル 1 つ + 暗号化 `game.pak`。
- **KAG 風タグ + TypeScript**: KAG3 タグ 161 種のうち 151 種に対応（残り 10 種は対象外）。ゲームロジックは TypeScript で書ける。
- **2 つのスクリプトエンジン**: V8（`deno_core`）と、自作の軽量インタプリタ `tsint`。配布ビルドは `tsint` だけで動く。
- **フル HD 対応**: 1280×720 を基準に、1920×1080 などでも UI が解像度に比例して拡縮する。
- **内蔵デコーダ**: PNG / JPEG / NIMG / WAV / OGG(Vorbis) / AVI(MJPEG) / VP9(IVF)。WebP も読める。Windows は H.264/MP4 を OS の Media Foundation で再生する。
- **配布ツール**: `noiria-pack`（暗号化 pak 作成）と `noiria-export`（Windows / Linux 向けの配布物一式を生成）。
- **ヘッドレス自動テスト**: 窓も音も出さずにシナリオを進めて PNG を出力できる。実行ごと・エンジン間でバイト一致する決定論的な動作。
- **プレイヤー向け UI**: セーブ/ロード/設定メニュー、バックログ、オート/スキップ、市販 ADV 風のモダン UI、ギャラリー。

## クイックスタート

このリポジトリだけでビルドして動かせる（`tsint` / `vp9dec` は crates.io から自動取得される）。Rust 1.100 以上（edition 2024）が必要。

```powershell
# サンプルゲーム（タグ網羅デモ）を起動（既定は V8 + tsint 同梱ビルド）
cargo run -p noiria-app -- games/sample

# デモゲーム（恋愛 ADV「星待ちの放課後」、3 エンド）を起動
cargo run -p noiria-app -- games/demo

# V8 なしの高速ビルドで tsint だけを使う
cargo run -p noiria-app --no-default-features --features engine-tsint -- games/sample --engine tsint

# 窓も音も出さずに自動進行してスクリーンショットを書き出す
cargo run -p noiria-app -- games/sample --autotest 30 --autotest-out target/autotest
```

操作: クリック/Enter = 送り、右クリック = メッセージ消し、S = スキップ、A = オート、H = バックログ、F5/F9 = クイックセーブ/ロード、Esc = システムメニュー、F11 / Alt+Enter = フルスクリーン（[`docs/runtime-ui.md`](docs/runtime-ui.md)）。

### 配布する

```powershell
# 配布用の実行ファイルをビルド（Windows。Linux 用は WSL 等で同様に）
cargo build --profile dist --no-default-features --features engine-tsint,dist -p noiria-app

# ゲームを暗号化 pak にまとめる
cargo run -p noiria-tools --bin noiria-pack -- --game games/demo --out target/demo.pak

# 配布物一式を生成（Windows 向け。Linux も出すには --bin-linux 等でバイナリを渡す。Releases のバイナリも使える）
cargo run -p noiria-tools --bin noiria-export -- --game games/demo --out target/export --targets windows --exe-name Hoshimachi
```

手順の詳細は [`docs/distribution.md`](docs/distribution.md)。

## 構成

```text
┌────────────────────────────────────────────────┐
│ ゲーム (games/xxx)                              │
│   main.ts + scenario/*.ks + assets/            │
├────────────────────────────────────────────────┤
│ タグシナリオフレームワーク (TS, runtime/kag)    │
├────────────────────────────────────────────────┤
│ エンジン API (TypeScript, runtime/api.ts)       │
├────────────────────────────────────────────────┤
│ ネイティブコア (Rust)                           │
│   V8 / tsint / SIMD CPU 合成 / テキスト /       │
│   トランジション / 音声・動画ストリーミング / Pak │
└────────────────────────────────────────────────┘
```

| パス | 内容 |
| --- | --- |
| `crates/noiria-core` | ウィンドウ/スクリプトエンジン非依存の純ロジック（合成・テキスト・コーデック・音声ミキサ・Pak・セーブ） |
| `crates/noiria-app` | 実行バイナリ `noiria`（Win32 / X11 ウィンドウ、ヘッドレス実行、スクリプトエンジン 2 種） |
| `crates/noiria-tools` | アセット生成（`gen-assets` / `gen-demo-assets`）と配布ツール（`noiria-pack` / `noiria-export`） |
| `runtime/` | エンジン同梱の TypeScript（`api.ts`・タグシナリオフレームワーク `kag/`）。バイナリへ埋め込まれる |
| `games/` | `sample`（タグ網羅デモ）、`demo`（3 エンド ADV）、`testbed`（検証専用） |

スレッドモデルや各サブシステムの設計は [`docs/architecture.md`](docs/architecture.md)。

## スクリプトエンジンと主な機能

| エンジン | 内容 |
| --- | --- |
| `v8` | `deno_core` / V8。開発ビルドの既定 |
| `tsint` | 自作 TypeScript インタプリタ。配布ビルドの既定。V8 を含まない軽量ビルドで動く |

選択は `--engine <v8|tsint>`（最優先）、`game.json` の `"engine"`、既定の順。両エンジンは同じ ops を共有し、同じ結果を返す。

主な CLI オプション（`noiria <ゲームディレクトリ> [...]`）:

| オプション | 内容 |
| --- | --- |
| `--engine <v8\|tsint>` | スクリプトエンジンを選ぶ |
| `--autotest [秒]` / `--autotest-out <dir>` | ヘッドレス自動テストとスクリーンショットの出力先 |
| `--autotest-script <file>` / `--autotest-fast` | 行指向 DSL による操作列の実行 / 実時間待ちの省略 |
| `--save-dir <dir>` | セーブ先の差し替え（環境変数 `NOIRIA_SAVE_DIR` でも可） |

`game.json`: `title` / `id` / `width` / `height` / `main` に加え、任意で `engine`、配布 pak から除外するファイルを指す `pack.exclude`（glob の配列）を持つ。

主な機能:

- **シナリオ**: KAG3 タグ（文字装飾・音声・複数メッセージレイヤ・ボタン/入力・トランジション/アニメ・セーブ/履歴・動画制御など）と Noiria 独自タグ。対応状況は [`docs/kag-tag-compat.md`](docs/kag-tag-compat.md)。
- **テキスト**: 日本語禁則処理、ルビ、インライン画像、縁取り、行揃え/行間、ゲーム同梱フォント。
- **音声**: WAV / OGG(Vorbis) を定数メモリでストリーミング再生。BGM / SE（16 バッファ）/ ボイス、フェード、クロスフェード。
- **動画**: AVI(MJPEG)・IVF(VP9) のフレーム精度の seek、イベント、区間ループ。
- **セーブ**: 30 枠 + オート/クイック、サムネイル、バックログ、完全スナップショット（`tempsave` / `goback` など）。
- **配布**: AES-256-CTR 暗号化 pak（NPK2。旧形式 NPK1 も読める）、圧縮プリセット（`lossless` / `balanced` / `compact`）・ニアロスレス制御（`--near-lossless 0|1|2`）・最適ハフマン+DRI JPEG・重複排除・同梱フォントのサブセット化（`used` / `safe` / `jis-l1`）。

## ドキュメント

| ドキュメント | 内容 |
| --- | --- |
| [`docs/architecture.md`](docs/architecture.md) | 構成・スレッドモデル・各サブシステムの設計・不変条件・制約 |
| [`docs/runtime-ui.md`](docs/runtime-ui.md) | 操作・ウィンドウ・システムメニュー・モダン UI・`KagOptions` |
| [`docs/kag-tag-compat.md`](docs/kag-tag-compat.md) | KAG3 タグ 161 種の対応表と KAG3 との挙動差 |
| [`docs/distribution.md`](docs/distribution.md) | 配布ビルド・`noiria-pack` / `noiria-export`・実行時の挙動・pak 除外 |
| [`docs/testing.md`](docs/testing.md) | テスト・ヘッドレス自動テスト・決定論の確認・計測・CI |
| [`docs/linux-dev.md`](docs/linux-dev.md) | Linux（WSL2）での開発・検証（X11 / ALSA / フォント） |
| [`docs/bgm-design-notes.md`](docs/bgm-design-notes.md) | サンプル BGM（手続き生成シンセ）の設計と品質ゲート |

## ライセンス

MIT（[`LICENSE`](LICENSE)）。配布物に含まれるサードパーティ依存は `crates/noiria-tools/THIRD-PARTY.txt`。

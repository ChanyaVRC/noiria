# アーキテクチャ

Noiria の構成・スレッドモデル・主要サブシステムの現在の設計と、守るべき不変条件・既知の制約をまとめる。
使い方は [`README.md`](../README.md)、配布は [`distribution.md`](distribution.md)、
シナリオタグは [`kag-tag-compat.md`](kag-tag-compat.md) を参照。

## レイヤ構成

```text
┌────────────────────────────────────────────────┐
│ ゲーム (games/xxx)                              │
│   main.ts + scenario/*.ks + assets/            │
├────────────────────────────────────────────────┤
│ タグシナリオフレームワーク (TS, runtime/kag)    │
│   .ks パーサ / プレイヤー / セーブ管理 / UI     │
├────────────────────────────────────────────────┤
│ エンジン API (TypeScript, runtime/api.ts)       │
├────────────────────────────────────────────────┤
│ ネイティブコア (Rust)                           │
│   V8(deno_core) / tsint(自作TSインタプリタ) /   │
│   SIMD CPU合成 / テキスト / トランジション /    │
│   ストリーミング音声・動画 / File-backed Pak    │
└────────────────────────────────────────────────┘
```

`runtime/api.ts` が呼ぶネイティブ関数表（ops）がスクリプトエンジンの**安定した境界**であり、
ops の実装（`crates/noiria-app/src/script/engine_state/`）は V8 / tsint の両エンジンで共用する。
V8 側は `#[op2]` の薄いラッパ、tsint 側は `globalThis.Deno.core.ops` へ登録したネイティブ関数から、
同じ `EngineState` メソッドを呼ぶ。そのためエンジンを差し替えてもゲームとタグシナリオフレームワークは変わらない。

## クレートと主要モジュール

| パス | 内容 |
| --- | --- |
| `crates/noiria-core` | ウィンドウ/スクリプトエンジン非依存の純ロジック。ヘッドレスでテストできる |
| `crates/noiria-app` | 実行バイナリ `noiria`。ウィンドウ（Windows: `win32.rs` / Unix: `x11/`）、ヘッドレス実行（`headless.rs`）、スクリプトエンジン 2 種（`script/`） |
| `crates/noiria-tools` | アセット生成（`gen-assets` / `gen-demo-assets` / `gen-icon`）、配布ツール（`noiria-pack` / `noiria-export`） |
| `runtime/` | エンジン同梱の TypeScript（`api.ts`、`kag/`、型定義 `noiria.d.ts`）。バイナリへ埋め込まれ、両エンジンで共用する |
| `games/` | `sample`（タグ網羅デモ）、`demo`（3 エンド ADV「星待ちの放課後」）、`testbed`（検証専用） |
| [`tsint`](https://github.com/ChanyaVRC/tsint) | 自作 TypeScript インタプリタ（独立クレート）。統合点は `script/tsint_engine/` |
| [`vp9dec`](https://github.com/ChanyaVRC/vp9dec) | 自作 VP9 デコーダ（独立クレート、AVX2 SIMD 搭載）。統合点は `codec/video.rs` の `Vp9Ivf` |

`noiria-core` の主なモジュール:

| モジュール | 役割 |
| --- | --- |
| `scene` / `compose` / `pixmap` / `scale` / `transition` | レイヤ構成、CPU 合成（x86_64 は AVX2/SSE2/SSSE3 SIMD、スカラー実装とビット完全一致）、バイリニア拡縮、トランジション |
| `text` / `font` / `uiraster` | 自作レイアウト（日本語禁則）、TTF パーサ + スキャンライン AA ラスタライザ、UI 部品（角丸矩形など）のラスタライズ |
| `codec` | PNG / JPEG / NIMG / WAV / OGG(Vorbis) / AVI(MJPEG) / VP9(IVF) デコード、PNG・NIMG・DEFLATE エンコード、FLAC 風 wav-flac、WebP、Windows の Media Foundation 動画 |
| `audio` / `mixer` / `wasapi_out` / `alsa_out` | 音声コマンドスレッド、純 Rust ミキサ、OS 出力層 |
| `assets` / `pak` / `crypto` | ゲームディレクトリ抽象 `GameDir`、暗号化 pak（NPK2 / NPK1）、AES-256-CTR / ChaCha20 |
| `savedata` | セーブデータの保存場所解決と入出力 |

## スレッドモデル

- **メインスレッド**: Windows は Win32 メッセージループ（`RegisterClassW` + `CreateWindowExW`、`MsgWaitForMultipleObjects` + `PeekMessage`。アニメ中は約 16ms タイムアウト、アイドル時は無限待機）、Unix は X11 コアプロトコル自作（libX11/xcb 非リンク）。`Arc<Mutex<Scene>>` を毎周期合成し、`StretchDIBits`（X11 は `PutImage`）で present する。トランジション完了時のページスワップもここで行う。
- **スクリプトスレッド**: `--engine` で選んだ実装が 1 本の OS スレッド上で動く。
  - `v8`: tokio(current-thread) + V8（deno_core）。TypeScript は deno_ast でその場変換して実行する。
  - `tsint`: tokio 非依存。自前の駆動ループ（タイマーヒープ + 入力の非ブロッキングポーリング + トランジション/オーディオのポーリング）で非同期 ops（`sys.wait` / `trans.wait` / `audio.waitEnd` / 入力ポンプ）を回す（`script/tsint_engine/`）。

  どちらも ops で `Scene` を書き換え、`WakeSink`（Win32 はチャンネル送信 + `PostMessageW(WM_APP)`、X11 はチャンネル送信）でメインループを起こす。
- **オーディオコマンドスレッド**（`noiria-audio`）: `AudioCmd` を受けて WAV / OGG(Vorbis) をストリーミングデコードし、`mixer::Mixer` へ供給する。チャンネルは BGM / BGM2（`[xchgbgm]` 用）/ Voice / SE（`buf=0..15`）。
- **オーディオ描画スレッド**（`noiria-audio-render`）: Windows は WASAPI 共有モード・イベント駆動（`wasapi_out.rs`）、Unix は `libasound` を `dlopen` で実行時ロードする ALSA（`alsa_out.rs`）。`Mixer::mix_into` でデバイスバッファを埋める。デバイスが無い環境ではコマンドを読み捨てて無音で続行する。Windows の COM オブジェクトはこのスレッド内で開いて使い切る（`codec/mf_video.rs` と同じアパートメント規約）。

## スクリプトエンジン

| エンジン | 内容 |
| --- | --- |
| `v8` | `deno_core` / V8。開発ビルド（既定 feature）の既定エンジン |
| `tsint` | 自作 TS インタプリタ（crates.io の [`tsint`](https://crates.io/crates/tsint)）。配布ビルド（`dist`）の既定エンジン。tokio 非依存で、V8 を含まない軽量ビルド（`--no-default-features --features engine-tsint`）で動く |

選択順は CLI の `--engine` > `game.json` の `"engine"` > 既定（開発ビルド `v8` / `dist` ビルド `tsint`）。
両エンジンの挙動一致は、同一シナリオの `--autotest` 出力 PNG のバイト一致と、`cargo test` の
ops 呼び出し列比較（`script/tag_harness.rs` が同じ `.ks` 断片を両エンジンで実行し、`EngineState` の記録した ops 列の完全一致を検証する）で担保する。

## 描画と合成

- 描画はすべて CPU 合成。`Scene` がレイヤ（背景・前景・メッセージ・UI）、tween、トランジション、画面揺れを保持し、`compose` が 1 フレームへ合成する。
- ゲームの論理解像度は `game.json` の `width` / `height`（サンプルは 1280×720、Full HD も可）。ウィンドウは論理解像度をアスペクト比を保ったレターボックスで表示し、マウス座標は表示倍率と黒帯を逆変換した論理座標でスクリプトへ渡す（`viewport.rs`）。
- KAG の UI（システムメニュー・モダン UI 等）は 1280×720 の設計座標で組み、画面サイズへ比例して拡縮する（異なる比率は中央寄せ）。
- トランジションは crossfade / universal（ルール画像）/ scroll。ページ合成キャッシュと SIMD ブレンドで、通常は 60fps の予算（16.6ms）に対して余裕を持って合成する（計測は [`testing.md`](testing.md)）。

## テキストとフォント

- `text` が自作レイアウトを担う。1 文字 1 グリフの素朴な折返しで、**日本語禁則処理**（行頭禁則はぶら下げ、行末禁則は道連れ）、ルビ、インライン画像、縁取り、疑似太字、行揃え（`align=`）と行間（`linespacing=`）に対応する。シェーピング・リガチャ・縦書きは非対応。
- `font` は TrueType（`glyf`）専用の TTF/TTC パーサとスキャンライン AA ラスタライザ（ヒンティングなし）を持つ。CFF（`'OTTO'`）フォントは非対応で、起動時に error ログを出して無視する。
- `font/registry.rs` が OS のシステムフォントディレクトリを起動時に 1 回走査し、family 名（ローカライズ名含む）から (パス, TTC index) を索引する。文字単位のグリフフォールバックに対応する。`games/<game>/fonts/*.ttf|ttc` を同梱するとシステムフォントより優先される。フォールバック順は OS ごとに決まる（Linux: `Noto Sans CJK JP` → `Noto Sans JP` → `TakaoGothic` → `IPAGothic` → `VL Gothic`）。
- システムフォントが 1 件も見つからない場合は、走査したディレクトリを添えて warn ログを出す。

## 音声

| フォーマット | 内容 |
| --- | --- |
| WAV | `codec/wav.rs`。PCM 8/16/24bit + float32。`StreamingWavSource` による定数メモリの逐次デコード |
| OGG (Vorbis) | `codec/ogg.rs` + `codec/vorbis/`。Xiph の Vorbis I 仕様と Ogg 仕様（RFC 3533）だけを参照したクリーンルーム実装。`StreamingVorbisSource` による定数メモリの逐次デコード |
| MP3 / FLAC | 非対応。読み込もうとするとエラーログを出して無音のまま続行する（panic しない） |

- ファイル・file-backed `.pak` の両方から `GameDir::open_reader` 経由でストリーミングする。シーク（`positionMs` の復元）とシームレスループに対応する。
- ミキサは線形補間リサンプラ、チャンネル変換、フェード、一時停止、ループ、演奏終了検知を持つ。BGM の再生位置は完全スナップショット（`tempsave` / `goback` / `gotostart`）に含まれ、復元時にその位置から再生し直す。

## 動画

`VideoSource` トレイトがシーケンシャル読み出し（`next_frame` / `next_frame_into` / `rewind`）と 0-based 表示フレームへの `seek_frame` を提供する。コーデックの追加は `VideoSource` 実装と `open_video_file()` / `open_video_reader()` の分岐で済む。

| コーデック | 内容 |
| --- | --- |
| MJPEG (AVI) | 自作の JPEG ベースラインデコーダ + AVI/RIFF パーサ（`codec/jpeg.rs` / `codec/video.rs`）。インデックスへ直接シークする |
| VP9 (IVF) | 独立クレート [`vp9dec`](https://crates.io/crates/vp9dec)（純 Rust・依存ゼロ・AVX2 SIMD）。IVF コンテナのみ対応（MP4 に包まれた VP9 や VP9 以外の FourCC の IVF は非対応）。シークは rewind + 表示フレーム単位の decode-forward。8/10/12-bit に対応し、10/12-bit は 8-bit 相当へ縮尺して表示する。再生中の解像度変更はフレームごとの寸法でレイヤを更新する |
| H.264 / MP4 など | Windows のみ OS 内蔵の Media Foundation にフォールバックする（`codec/mf_video.rs`）。pak 内の MP4 は再生できない（Media Foundation が実ファイルパスを要求するため） |

- AVI / IVF は `Read + Seek` でフレーム単位に読み、`next_frame_into`・`Pixmap::from_rgba_opaque`・`Arc<Pixmap>` のリサイクルでフレームごとの大容量確保を避ける。
- 動画タグは `slot=0` のみ。`frame=`（0-based 表示フレーム）と `position=`（ms）の両方を指定した場合は `frame=` を優先する。区間ループは `[start,end)`、period event は 1 回発火、loop/prepare/segLoop は latch。
- 再生世代と scene→control の commit gate により、decode 中の seek・区間設定・イベント登録・停止が旧フレームや旧イベントを新しい状態へ漏らさない。

## 画像と pak

- **画像**: PNG（8bit 非インターレース）・ベースライン JPEG・NIMG を自作デコーダで、WebP（VP8L ロスレス / lossy）を `codec/webp.rs`（`image-webp` を 1 モジュールに隔離）で読む。形式は拡張子ではなくマジックバイトで判定し、非対応形式は明確なエラーを返す。PNG エンコード（スクリーンショット/セーブサムネイル用）は IHDR/IDAT(zlib)/IEND と CRC32 を自作している。
  - **NIMG**（`codec/nimg.rs`）: pack が `.png` の代わりに格納する自作のロスレス画像形式（v1 / v2 の両方を復号、`encode` は v2 を出力）。v2 は全ゼロ透過余白の可逆タイトクロップ → 適応色変換（Subtract-Green / 8bit wrap YCoCg-R / 無変換）→ 16px タイルごとの 16 種空間予測 → 最大 35 文脈の静的 12bit rANS で符号化し、画像を最大 64 本の横帯（strip）と各帯内 8 レーン水平サブストリップに分けて独立・並列復号する。6.5 万画素以上かつ複数帯なら常駐スレッドプール（`codec/pool.rs`）で帯ごとに並列デコードする。壊れた入力は `Err` を返す（各帯の終端状態とストリーム長まで検査する）。
- **JPEG の並列デコード**: リスタート間隔（DRI）つきのベースライン JPEG は、画素数が約 50 万以上のとき、エントロピー符号化データを RST マーカーで区間に分けて複数スレッドで復号し（区間ごとに DC 予測が 0 に戻るので独立に復号できる）、YCbCr→RGBA 変換も行バンドに分けて並列に行う。結果は逐次デコードとビット単位で一致する。RST の個数が DRI と合わない・RST 以外のマーカーが混ざる等、逐次と同じ解釈にできないストリームは逐次経路に戻り、従来と同じエラーを返す。リスタートなしの JPEG はエントロピー復号を逐次で行い、画素数が十分な場合は YCbCr→RGBA 変換のみ行バンドで並列化する。
- **PNG のフィルタ解除**: 3 / 4 バイト/画素（RGB・RGBA）の Sub / Up / Average / Paeth は SSE2（x86_64 の標準機能）で 1 画素ずつ解く。スカラー実装とビット完全一致（差分テスト）で、それ以外の色型・x86_64 以外ではスカラー実装を使う。
- **SIMD**: x86_64 では実行時に CPU 機能を検出し、AES-NI（AES-256-CTR）・AVX2（ChaCha20 の 8 ブロック並列、JPEG の IDCT と YCbCr→RGB 変換、NIMG v2 の 8 レーン rANS・予測・逆色変換・プリマルチプライ）・PCLMULQDQ（CRC32）を使う。どれもスカラー実装と出力がビット単位で一致し（差分テストで確認）、機能が無い CPU や x86_64 以外ではスカラー実装に戻る。
- **`GameDir`**（`assets.rs`）: すべてのゲーム資産（画像/フォント/音声/動画/スクリプトモジュール）の読み込みはこの 1 点に集約する。`Backend::Dir`（実ディレクトリ）と `Backend::Pak`（NPK2 / NPK1 pak）の 2 種類があり、パスジェイル（`..`・絶対パス・ドライブレターの拒否）は両方で共通。
- **pak**（`pak.rs`）: エントリ本体とインデックス（ファイル名一覧）を暗号化する。書き出しの既定は NPK2（AES-256-CTR）、旧形式 NPK1（ChaCha20, RFC 8439）も書き出せる（`noiria-pack --pak-format npk1`）。両形式はレイアウトが同じで暗号だけが異なり、`Pak::open` / `Pak::open_file` はマジックで判別してどちらも読む。脅威モデルは「エクスプローラで素材を気軽に抜き出す」程度の抑止で、MAC は持たず、整合性は各エントリの CRC32（展開後の平文）で確認する。ファイルレイアウトの詳細は `pak.rs` の冒頭ドキュメントを参照。
  - nonce はマジック 4 バイト + `entry_id`（LE 8 バイト）。カウンタはエントリ内オフセットから直接求まるので、任意位置から復号を始められる。
  - ヘッダは `key_check`（nonce 全ゼロ・オフセット 0 のキーストリームの先頭 8 バイト）を持ち、鍵違いは復号を試みずに即エラーにする。
  - コーデックは `0`=stored / `1`=生 DEFLATE / `2`=wav-flac。`png jpg jpeg ogg avi ivf mp4 webp` は無条件で stored、それ以外は DEFLATE を試して縮まなければ stored。
  - `PakEntryReader`（`Read + Seek`）は stored エントリだけに対応する（DEFLATE ストリームは任意位置から再開できないため）。動画コンテナは常に stored にする。
  - pak のオープンはヘッダと暗号化インデックスだけを読み、エントリ実体は位置指定 I/O（Windows `seek_read` / Unix `read_at`）で都度取得する（file-backed）。pak 全体を RAM に常駐させない。
  - 鍵は ① 実行ファイルの `KEY_SLOT`（`noiria-export` がバイナリパッチする）② 環境変数 `NOIRIA_PAK_KEY`（64 桁 hex）③ 開発用の固定鍵、の順で解決する。開発用固定鍵は公開情報で秘密ではない。
- **wav-flac**（pak 内の透過コーデック）: 16bit PCM / 1-2ch の WAV を FLAC 風サブセット（fixed predictor 0-4 + LPC 1-8 + Rice 符号。本家 FLAC とのビットストリーム互換はない）で可逆圧縮する。読み込み時に元の WAV バイト列を完全復元するため、エンジンの WAV 経路とシナリオ側の `.wav` 参照は変わらない。エンコーダ（`noiria-tools/src/flac_enc.rs`）とデコーダ（`noiria-core/src/codec/flac_subset.rs`）は、対称な実装が round-trip のバグを隠さないよう別クレートで独立に実装している。
- **pack 時の変換**（`noiria-tools/src/pack.rs`）: `--preset lossless|balanced|compact` に従い、`.png` を NIMG / WebP（`webp_fast.rs`: デコーダの高速経路だけを通るサブセット VP8L）/ 4:4:4 JPEG、`.wav` を wav-flac / OGG Vorbis、`.ttf` をサブセット（`font_subset.rs`）へ変換する。パス・拡張子は元のままで、エンジンはマジックバイトで判別する（OGG を `.wav` のパスで格納しても `audio.rs` が `OggS` を見て Vorbis として再生する）。どの候補もエンジンのデコーダで検証し、元より小さい場合だけ採用する。変換はエントリごとに全コアで並列に行い、出力は並列度によらず同じ。詳細は [`distribution.md`](distribution.md) を参照。

## セーブデータ

- 保存先は `%APPDATA%\Noiria\<game-id>\data\save\`（Windows）などの OS ユーザーデータ領域。`--save-dir <dir>` または環境変数 `NOIRIA_SAVE_DIR` で差し替えられる。ネイティブ側は保存場所の解決と入出力だけを担当し、中身（JSON）の構造はスクリプト側が決める。
- ラベル通過時点の状態（位置・変数 `f`・レイヤ・BGM・メッセージレイヤ構成・履歴・保存日時・本文抜粋）を記録し、ロード時にパスから再構築する。サムネイルは `<slot>.png`。システム変数 `sf` と既読情報は `sys.json`。
- 旧形式のセーブデータは空欄/既定値で補完して読める（レイヤ構成を持たない v1 は v2 へ移行する）。
- 完全スナップショット（`tempsave` / `record` / `startanchor`）は表示中のメッセージ内容と BGM 位置を含む。`trail`（`record` / `goback` の履歴リング、上限 30 件）はセーブをまたいで永続化される。

## ヘッドレス実行と決定論

`--autotest` / `--autotest-script` は窓も音も出さずに実行する。出力フレームを run 間・エンジン間で一致させるため、時間と同期を次のように設計している。

- **仮想クロック**（`clock.rs` の `Clock`）: ヘッドレスは `Clock::Virtual` を使い、`headless.rs` のフレームループだけが 1 tick = 16ms ずつ進める。スクリーンショット/クリックの発生時刻、tween・トランジション・文字送りの開始時刻と進捗評価、スクリプト側のタイマー（`sys.wait`、tsint のタイマーヒープ、`audio.waitEnd` の猶予）がすべて同じクロックを参照する。windowed は `Clock::Real`。
- **ロックステップ**: ヘッドレスは入力イベントを送るたびにスクリプト側の処理完了を待ち（`InputSync`）、仮想 tick を進めるたびに、スクリプト側がその時点で処理すべきタイマー・オーディオ猶予・入力をすべて処理してアイドルへ戻るのを待つ（`TickSync`、`bridge.rs`）。tsint は drive ループが、V8 は `op_wait` の watch バリアと `run_script` のポーリングループが完了を報告する。
- **メモリ順序**: `Clock` の時刻は `Relaxed` で読み書きし、`TickSync` の `SeqCst` が運ぶ happens-before に依存して正しさを保つ。tsint の drive ループは必ず `requested_generation()` → `Clock::now()` の順で読み、V8 は `request()` を `Clock::advance()` より前に呼ぶ。ここを弱める変更をするときは両方の根拠を見直すこと。
- 結果として、同一シナリオの `--autotest` 出力 PNG は V8 / tsint の間でも、実行ごと・dir / pak の間でもバイト一致する。

## メモリ・性能設計

- **ストリーミング**: 音声・動画・pak はいずれも定数〜上限つきのメモリで動く（上記）。
- **画像キャッシュ**: 一般 `[image]` 向けに 64 MiB のバイト上限つき LRU（`UiCaches::images`、デコード済み `Arc<Pixmap>` を共有）、インライン画像向けに 16 MiB 上限の LRU（`TextEngine::image_cache`）。
- **画像の先読み**: KAG プレイヤーは実行位置から先 64 コマンドの `[image]` / `[pimage]`（マクロ経由は呼び出し引数で解決、`&` 式や解決できない `%param` は見送る）を走査し、まだ依頼していない画像を `api.sys.prefetchImages` で `Prefetcher`（`script/ui_cache.rs`、1 本のワーカースレッド）へ渡す。ワーカーは画像をデコードして `UiCaches::images` へ入れるので、実表示の `load_image_cached` はキャッシュに当たる。ワーカーがデコード中の画像は表示側が二重にデコードせず完了を待つ（失敗時は待機を解いて表示側が従来どおりエラーにする）。1 回の依頼は 8 枚、待機は 32 枚、1 ジョブの挿入は 32 MiB（キャッシュ上限の半分）まで。先読みは同じ `load_image_checked` の結果を入れるだけなので表示結果は変わらない。
- **CPU コンポジタ**: SIMD カーネル（`blit_over_clipped` / `lerp_from` / `universal_from` / `to_bgrx_u32` / `from_rgba_straight`）はスカラー実装とビット完全一致をテストで保証する。`scale_bilinear` は永続ワーカープールと `AxisCache` を使う。
- **ビルド**: `[profile.dist]` は release（`opt-level=3`）+ `lto=thin` + `strip=symbols` + `panic=abort`。`panic=abort` はコードが `catch_unwind` を使わないことを前提にする。
- **tsint**: O(1) ハイブリッド `PropMap`、反復 undo-trail 正規表現、非キャプチャローカル変数の非ボックス化、trial-deletion 循環参照回収 GC を備える。

## 外部依存の方針

目標は外部依存を持たない完全自作であり、外部クレートは 1 モジュールに隔離して内側の型だけを公開する（差し替えるファイルが 1 つで済む）。

| 領域 | 現状 |
| --- | --- |
| 合成・トランジション・シーン・テキスト・フォント・音声デコード/ミキサ・PNG/JPEG/WAV/OGG・暗号・pak・ウィンドウ（Win32 / X11）・音声出力（WASAPI / ALSA） | 自作（OS の境界 API は直接呼ぶ） |
| スクリプトエンジン | 自作 `tsint`（crates.io 公開）と V8 / `deno_core` + `deno_ast` を並走。開発ビルドの既定は V8、配布ビルドは tsint。ops が安定した境界なので、V8 の置換・削除はゲームとフレームワークに影響しない |
| 動画 VP9 | 自作 `vp9dec`（crates.io 公開） |
| WebP | 外部 `image-webp`（`codec/webp.rs` に隔離。公開 API は `decode_rgba` / `encode_lossless` のみ） |
| H.264 / MP4 | Windows の Media Foundation（OS 境界 API。HEVC は特許のため自作せず Media Foundation のまま） |
| その他 | `directories`（セーブ先解決）、`serde` / `serde_json` / `anyhow` / `log` / `crossbeam-channel` など |

ライセンス表記は `crates/noiria-tools/THIRD-PARTY.txt`（`cargo metadata` の実依存グラフと `third_party_check.rs` で突き合わせる）。

## 開発上の不変条件

1. **`runtime/kag/` の値 import は一方向に保つ**（`player.ts` → `tags.ts` / `buttons.ts` / `anim.ts`）。tsint は import を評価順に解決するため、循環があると未評価のバインディングが `undefined` のまま残り実行時に `TypeError` になる（V8 は live binding で解決できてしまうため気付きにくい）。
2. **複数 `await` ループは `jumpRequest` を確認する**。タグハンドラ/プレイヤー内で `await` を複数回行うループは、各 wait の後に `jumpRequest` を見て早期 return する（`KagPlayer.waitWhile()` を再利用）。怠るとジャンプ後のレイヤへ旧シナリオのテキストが紛れ込む。
3. **tsint の op 呼び出し順は意図的**。tsint リポジトリの回帰テストが初期化時の op 呼び出し列を厳密比較する。`applyMessageLayerConfig` の分割（2 回の `layer.set`）など一見冗長な順序をまとめない。
4. **tsint で `for...of` + クロージャを使わない**。ループ変数をクロージャへ閉じ込める場合は `forEach` / `map` のコールバック反復を使う（tsint はループ変数のスロットを使い回し、全クロージャが最終値を共有する）。`Array.from`・型位置の負数リテラルも避ける。
5. **テキストレイアウトの追記不変条件**: 前方テキストのグリフ位置は追記で変わらない（`ops_text` の追記キャッシュの前提。`appending_keeps_prefix_glyph_count` 系テストが監視する）。行送りをセグメント単位で可変にする変更はこれを壊す。ルビは行送りを変えず baseline を一律にシフトし、インライン画像は行高を変えずはみ出しを許容する。
6. **表とコードの同期**: [`kag-tag-compat.md`](kag-tag-compat.md) と `runtime/kag/tags.ts` は `crates/noiria-app/tests/kag_tag_compat.rs` が機械照合する。タグやスタブを増減するときは両方を更新する。
7. **TS 側の権威状態とネイティブ状態を二重管理しない**。レイヤの位置・内容は「TS 側の権威状態（`MessageLayer.cfg` / `segs` / `links` など）→ ops でネイティブへ反映」が正方向。ネイティブ状態を直接書き換える経路を追加すると、TS 側ミラーと食い違い「次に cfg が再適用されるまで直らないズレ」になる。新機能がネイティブ状態を触るときは、TS 側の権威状態も同時に更新するか、cfg 駆動のメッセージレイヤを対象から除外する。
8. **OS 境界の外から値を受け取る入口は検証する**。ゲームファイル・セーブ・フォントなどの外部入力は境界チェック付きで解析し、壊れた入力で panic しない（フォントは破壊 fuzz テストあり）。

## 制約・非対応範囲

| 領域 | 現状 |
| --- | --- |
| テキスト | シェーピング・リガチャ・カーニング・縦書き（`hch` は平文フォールバック）。`hact` はテキスト記録のみ |
| 入力 | IME（`edit` / `input` / `ask` は変換確定後の文字のみ）、ゲームパッド（メニュー/選択肢はキーボードとマウスのみ） |
| フォント | TrueType のみ（CFF/OTF 非対応） |
| 画像 | 16bit PNG・インターレース PNG・プログレッシブ JPEG・PNG/JPEG/WebP 以外の形式は非対応 |
| 動画 | pak 内の MP4 は再生不可（`.avi` / `.ivf` を使う）。IVF 以外の VP9 は非対応。HDR（PQ/HLG）のトーンマップはなく、10/12-bit は SDR として表示する。MPEG-1 の自作デコーダはなく、Windows の Media Foundation が対応していれば再生できる |
| 音声 | MP3 / FLAC 非対応。BGM のループポイント指定は未対応（曲全体のループのみ。`setbgmlabel` は対象外） |
| トランジション | `[trans layer=]` は全画面トランジションへフォールバックする |
| UI 文字列 | システムメニュー/確認ダイアログ/トーストは日本語固定 |
| 配布 | ゲームごとの exe ファイルアイコン（PE `.rsrc` パッチ）は未対応（ウィンドウ/タスクバーのアイコンは対応）。`noiria-export` はクロスコンパイルしない |
| 検証できていないもの | Win32/X11 の可視ウィンドウでの目視確認（DPI 拡大の初期サイズ、リサイズ/レターボックス、F11 / Alt+Enter、実クリック位置）、実音声デバイスでの再生、素の Linux 実機。検証は `cargo test`・`--autotest`・不可視ウィンドウ/Xvfb の統合テスト・ALSA null デバイスの範囲 |

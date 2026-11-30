# テスト・ヘッドレス実行・CI

## テストコマンド

```powershell
cargo test                                                                # ワークスペース全テスト（V8 + tsint）
cargo test -p noiria-app --no-default-features --features engine-tsint    # V8 抜きの高速テスト（CI と同構成）
cargo clippy --workspace --all-targets -- -D warnings                     # 警告 0 が基準
cargo fmt --all --check
cargo run --release -p noiria-core --example bench                        # 合成ホットパスの計測
.\scripts\feature-build-matrix.ps1                                        # feature 構成ごとのビルドと clippy
```

`scripts/feature-build-matrix.ps1` は default / `engine-v8` のみ / `engine-tsint,dist` の 3 構成が `cargo build` で通り、各構成の
`cargo clippy -- -D warnings`（依存クレート分を含む）が警告 0 であることを確認する。

PowerShell で V8 を含むビルドを cargo 実行するときは、作業ディレクトリのドライブ文字を大文字（`Set-Location 'C:\...\noiria'`）にすること。
小文字の `c:\` や Git Bash の cwd だと v8 のビルドスクリプトが別ドライブと誤認し、symlink 作成（権限エラー 1314）で panic する。

Linux / WSL2 での検証手順は [`linux-dev.md`](linux-dev.md) を参照。

## テストの範囲

- V8 / tsint の ops・KAG タグ挙動比較（`script/tag_harness.rs` が同じ `.ks` 断片を両エンジンで実行し、ops 列の一致を検証）
- タグ対応表と `runtime/kag/tags.ts` の機械照合、✅ タグのカバレッジ照合（`tests/kag_tag_compat.rs`、`script/tag_behavior_tests.rs`）
- シナリオのラベル整合性（`tests/scenario_labels.rs`）
- 動画の厳密 seek / event / 区間ループと競合の回帰
- SIMD とスカラー実装のビット一致、file-backed Pak、ストリーミング音声/動画、LRU キャッシュ、各コーデック
- OS 別の Win32 / WASAPI / Media Foundation、X11 / ALSA 経路
- 音声アセットの数値品質（`crates/noiria-tools/tests/audio_quality.rs`、`demo_audio_quality.rs`。[`bgm-design-notes.md`](bgm-design-notes.md) 参照）
- 配布: pak の round-trip、`noiria-export` の CLI、`THIRD-PARTY.txt` と実依存グラフの突き合わせ

## ヘッドレス自動テスト（`--autotest`）

```powershell
cargo run -p noiria-app -- games/sample --autotest 30 --autotest-out target/autotest
```

窓も音も出さずにシナリオを自動進行（合成クリック/キーで送り・選択肢・ホバー・セーブロード・メニューまで実施）し、合成フレームを PNG で書き出す。描画・進行のスモークテストや CI に使う。
`games/testbed/` は選択肢を出しっぱなしにする検証専用ゲーム（ホバーハイライト等の確認用）。

| オプション | 内容 |
| --- | --- |
| `--autotest [秒]` | 仮想時間の上限（既定 25 秒。`--autotest-script` と併用時の既定は 3600 秒） |
| `--autotest-out <dir>` | PNG の出力先（既定 `target/autotest`） |
| `--autotest-script <file>` | 固定の振付の代わりに行指向 DSL を実行する |
| `--autotest-fast` | 16ms の実時間スリープを省いて仮想時間だけ進める（スクリプト実行時のみ有効。毎 tick の合成もしない） |
| `--save-dir <dir>` | セーブ先を差し替える（環境変数 `NOIRIA_SAVE_DIR` でも可） |
| `--engine <v8\|tsint>` | スクリプトエンジンの選択 |

### スクリプト駆動 autotest

```powershell
cargo run -p noiria-app -- games/demo --engine tsint `
  --autotest-script games/demo/autotest/hinata.txt --autotest-fast `
  --autotest-out target/autotest-demo/hinata --save-dir target/autotest-demo/save-hinata
```

```text
# コメント            wait 500          仮想時間で待つ(ms)
click 1150 600        rclick 640 360    move 160 560   （座標は論理解像度。click は直前に同座標の move を送る）
key Enter / keyup Control / key Space   shot title_01  （<out>/title_01.png を保存）
repeat 20 { click 1150 600 ; wait 400 } （1 行完結の繰り返し。入れ子可、コマンドは ; で区切る）
```

- 時間は仮想クロック + ロックステップ（イベントごとにスクリプト側の応答を待つ）で進む。スクリプトの末尾、またはゲームの `[close]` で終了し、終了コードは 0（ゲームスクリプトが致命エラーで終了した場合は非 0）。
- **`--save-dir` は必ず指定し、実行ごとに空のディレクトリにする**。実際の `%APPDATA%\Noiria\<id>` を汚さず、前回の `sf.*`・設定（到達済みエンド表示や文字速度に影響する）を持ち越さないため。
- `games/demo/autotest/{hinata,shiori,normal}.txt` はデモの 3 エンドルート（タイトル・各選択肢・エンド CG・エンド名の行・おまけ画面を撮る）。クリック数は `.ks` の `[np]` 数に依存するので、シナリオを変えたらスクリプト冒頭のコメントの内訳を見直す。

### 決定論の確認

`scripts/autotest-compare.sh` は、同一ゲームの `--autotest` を N 回（既定 3 回）× エンジンごとに実行し、全フレームがバイト一致するか（決定論）と、V8 と tsint で一致するかを確認する（`-e` でエンジン、`-S` でスクリプト、`-g` で `.pak` も指定できる）。
仮想クロックとロックステップの仕組みは [`architecture.md`](architecture.md)「ヘッドレス実行と決定論」を参照。

## 計測

- `cargo run --release -p noiria-core --example bench`: 合成ホットパス（`compose` の通常/クロスフェード/ルールトランジション、`blit_over`、`to_bgrx_u32` など）を計測する。60fps の予算は 16.6ms。結果はマシン依存なので、変更前後を同じマシンで比べる。
- 実機の遅さの切り分けは環境変数 `NOIRIA_PROF=1`（[`distribution.md`](distribution.md)「実機の遅さを切り分ける」）。開発用に Windows では `--bench-window WxH --bench-script <DSL>` で、不可視ウィンドウ・無音のまま実ウィンドウの経路へ入力を注入できる。

## CI/CD（GitHub Actions）

- **`.github/workflows/ci.yml`**（push / PR）:
  - `rustfmt + clippy`（Linux）: `cargo fmt --all --check` と `-D warnings` の clippy
  - `test`（Ubuntu / Windows）: `noiria-core`・`noiria-tools`・`noiria-app`（`engine-tsint`）のテスト。Linux では TrueType の日本語フォント `fonts-ipafont-gothic` を導入する
  - `dist-build`（Ubuntu / Windows）: `dist` ビルド + `noiria-pack` / `noiria-export` のビルド + `--autotest` スモーク
- **`.github/workflows/release.yml`**（`v*` タグ）: Windows（`x86_64-pc-windows-msvc`, `.zip`）と Linux（`x86_64-unknown-linux-gnu`, `.tar.gz`）のプリビルドバイナリ（`noiria` / `noiria-pack` / `noiria-export`）と `SHA256SUMS.txt` を `--locked` でビルドし、[GitHub Releases](https://github.com/ChanyaVRC/noiria/releases) へ公開する。タグはワークスペースの `Cargo.toml` の version と一致している必要がある。

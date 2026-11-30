# ランタイム UI と操作

タグシナリオフレームワーク（`runtime/kag/`）が提供するプレイヤー向け UI と、ウィンドウの動作をまとめる。
`KagOptions` で見た目と機能を切り替える（既定はすべて従来どおり classic UI）。

## 操作

| 操作 | 動作 |
| --- | --- |
| クリック / Enter | 送り |
| 右クリック | メッセージ窓を消す（`[rclick]` で変更可） |
| S / A | スキップ / オート |
| H / PageUp / ホイール上 | バックログ |
| F5 / F9 | クイックセーブ / クイックロード（画面上部に約 1.2 秒のトースト） |
| Escape | システムメニュー（セーブ / ロード / 設定のタブ。右クリック・Esc で閉じる） |
| F11 / Alt+Enter | ボーダーレスフルスクリーン切替 |
| ↑↓←→ + Enter + Esc + Tab | メニュー・選択肢をキーボードで操作 |

- **選択肢**（`[link]`）は ↑↓ で選び Enter で決定できる。選択肢が出た時点でオートセーブ枠へ自動保存する（`[autosave enabled=false]` で停止）。
- **バックログ**は話者名つき。ボイスのある行はクリックで再生でき、ホイール・↑↓・PageUp/Down でスクロールする。
- **システムメニュー**: セーブ/ロードは 1 ページ 6 枠 × 5 ページ（30 枠）+ オート/クイック枠（A / Q ページ）で、各枠にサムネイル・保存日時・章名（ラベルの `|` 以降）・直近の本文冒頭を出す。上書き / ロード / 削除 / タイトルへ戻る / ゲーム終了は確認つき。
  設定は BGM/SE/ボイス音量・文字速度・オート速度・未読もスキップ・メッセージ窓の濃さと「初期設定に戻す」で、スライダーはクリック位置で値が決まり、変更は即時反映して自動保存する。

## ウィンドウ

- 起動時はモニタの DPI 倍率（150% / 200% でも極小にならない）で、作業領域に収まる最大まで拡大して開く。`WM_DPICHANGED` に追随する。
- ドラッグでリサイズ・最大化でき、アスペクト比を保ったレターボックス（黒帯）で表示する。マウス座標は表示倍率と黒帯を逆変換した論理座標でスクリプトへ渡る（`viewport.rs` の純関数）。
- F11 / Alt+Enter でボーダーレスフルスクリーンに切り替える（X11 は WM の `_NET_WM_STATE_FULLSCREEN`。WM が無い環境では無効）。
- キーのオートリピートは送らず、`keyup` を送出する。
- 閉じるボタンはスクリプトへ `WindowClose` を送る（保存してから終了できる）。2 秒以内に終了しなければ強制終了する。
- dist ビルド（Windows）の致命エラーは `MessageBoxW` で表示する（ヘッドレスとテストでは出さない）。

## KagOptions

| オプション | 内容 |
| --- | --- |
| `systemButtons: true`（または `{ items?, color?, textColor? }`） | メッセージ窓の直上・右寄せに Q.SAVE / Q.LOAD / SAVE / LOAD / AUTO / SKIP / LOG / MENU を常設する。クリック待ち・文字送り・`[s]` のどれでも押せ、AUTO/SKIP は ON を強調する。窓を隠す操作・`[layopt visible=false]`・`[sysbar visible=false]` では一緒に隠れる |
| `title: { storage, target? }` | システムメニューに「タイトルへ戻る」を出す |
| `message: { frame, color, marginX/marginR/marginY/marginB, ... }` | メッセージ窓のスキン。`[position frame= color= marginl= margint= marginr= marginb=]` でも変更できる。`frame` は窓サイズ一致の背景画像で、窓と一体に隠れ、濃さ設定に従う |
| `namePlate: { color?, textColor? }` | 名前欄の色 |
| `sound: { hover?, click? }` | リンク/メニューの選択音。未指定は click が `click.wav`、hover は無音 |
| `ui: "classic" \| "modern"` | UI の見た目（既定 `"classic"`） |
| `choices: { style: "inline" \| "buttons" }` | 選択肢の見せ方（既定は modern なら `"buttons"`、classic は `"inline"`） |
| `titleScreen` / `gallery` | モダン UI のタイトル画面とギャラリーの宣言（下記） |

`[autosave enabled=false]` / `[sysbar visible=false]` でタイトル画面などのオートセーブ・常設ボタンを止められる（ロードすると有効に戻る）。

実装は classic が `runtime/kag/{ui,menu}.ts`、modern が `runtime/kag/{mui,mhud,mtitle,mmenu}.ts`。
モダン UI 用の描画 op は `layer.panel` / `loadImageScaled` / `cropTo`・`cropW` と、サムネイル用の `loadSaveThumb(…, w, h)` / `thumbCapture(w, h)` / `thumbSave`。

## モダン UI（`ui: "modern"`）

市販 ADV 風の見た目。デモ `games/demo` が使う。

- **会話画面**: 下部の全幅の帯（上端が透明へ溶ける暗幕。「メッセージ窓の濃さ」設定が効く）の中央寄せカラム（1 行 30 字前後）に本文を出す。話者名は本文の左上にアクセント色 + 細いバー、クリック待ちは本文末尾の小さな ▼（ゆっくり上下・明滅）。システムボタンは帯の下端右寄りの小さなテキストボタン列（ホバーで明るくなり下線が左から伸びる、Auto/Skip の ON はアクセント色）。
- **選択肢**（`style: "buttons"`）: `[s]` で止まった時点の `[link]` 群を画面中央の縦並びの横長ボタンにする。シナリオの書き換えは不要で、`[link]` の前の地の文は窓に残り、リンクの文字は窓に出さずボタンのラベルにする（先頭の空白・▶ は除く）。`exp=` リンクも動く。背景を少し暗くして上から順にフェード + スライドで現れ、ホバー/↑↓ で枠と左バーがアクセント色になり、選択時は選ばれた 1 つが光って他が消える。
- **タイトル**: `KagOptions.titleScreen: { name, subtitle?, tagline?, version?, menu: [{ label, sub?, action? | target?/storage? | exp? }] }` を宣言し、シナリオは `[titlescreen]` と書くだけ。`action` は `"continue"`（ロード画面。セーブが無いと無効表示）/ `"gallery"` / `"config"` / `"exit"`（確認つき）。ロゴ → 項目の順にフェードインし、項目はホバーで右へ寄りアクセントの線が伸びる。メッセージ窓はタイトル用に隠す（`[layopt layer=message0 visible=false]`）。`sys.gallery()` でシナリオからもギャラリーを開ける。classic では `[titlescreen]` は未対応（warn して `[s]` として動く）。
- **メニュー**: セーブ/ロードはサムネイルが主役の 3 列 × 2 行のカード（ホバーで浮く、ページ切替はスライド、削除は × ボタン）。設定は「SOUND / TEXT / SYSTEM」のグループ見出しと細いスライダー・セグメントコントロール。バックログは話者名（左）と本文（右）の 2 カラム。確認ダイアログは中央のカード（はい = アクセント塗り）、トーストは上部中央からスライドイン、オート/スキップ中は右上にバッジを出す。
  すべての出現/消滅/ホバーは 120〜220ms のイージング付きアニメで、仮想クロック駆動のためヘッドレスでも V8/tsint のフレームが一致する。
- **ギャラリー**: `KagOptions.gallery: [{ flag, image, title }]`（`flag` は `sf` の変数名。真なら解放済み = CG サムネイル + 名前、偽なら鍵つきの「？？？」）。クリックで全画面表示、もう一度クリックで戻る。

## 動画再生

`[video storage=xx.avi layer=1 loop=true frame=0 position=0]` / `[wv]` / `[stopvideo]` で再生する。詳細な制御タグ（`openvideo` / `preparevideo` / `playvideo` / `pausevideo` / `resumevideo` / `rewindvideo` / `videoevent` / `videosegloop` / `wp`）と対応コーデックは [`kag-tag-compat.md`](kag-tag-compat.md) と [`architecture.md`](architecture.md) を参照。

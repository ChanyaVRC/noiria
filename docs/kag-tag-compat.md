# KAG3 タグ対応表

Noiria の `.ks` シナリオパーサ・`KagPlayer`（`runtime/kag/`）が対応する KAG3 タグの一覧と、KAG3 との挙動差。

## 集計方法・出典

- タグ全数は krkr2doc の Tags.html カテゴリ別索引と kirikirikag.sourceforge.net のキーワード索引の和集合（**161 種**）。
  出典列が `sourceforge` のタグ（`ask`／`entersebuf`）は sourceforge 版のみに存在する拡張タグで、それ以外は `krkr2doc`。
- ステータス:
  - ✅ 対応済み（151 種）。
  - ➖ 対象外（10 種）。実装しない方針で、理由は備考欄に書く。`tags.ts` の `STUB_REASONS` に登録され、
    呼ぶと「対象外: 理由」を 1 回 warn して no-op になる。
- Noiria 独自拡張タグは KAG3 標準タグ一覧に無いため、この表には含めず末尾の別セクションに載せる。
- この表と `runtime/kag/tags.ts` の実装は `crates/noiria-app/tests/kag_tag_compat.rs` が機械照合する
  （表の行数・✅/➖ の件数、✅ タグのハンドラ登録、➖ タグと `STUB_REASONS` の一致、表に無いハンドラの検出）。
  ✅ タグはすべてタグ振る舞いテスト（`script/tag_behavior_tests.rs`）のシナリオ断片に出現することも確認される。
  行を増減するときはこの 2 つのテストの期待値も合わせる。

## 対応表（161 タグ、五十音/アルファベット順）

| タグ | 状態 | 出典 | 備考 |
| --- | --- | --- | --- |
| `animstart` | ✅ | krkr2doc | `layer= page= storage= left=/x= top=/y=`。`storage=` は .asd アニメ定義ファイル（`assets/fg/` 相対）。**最小サブセット**（`セル番号,graphic,wait` の行 + `loop=true` または `loop=false` + `;` コメント/空行のみ）をパースし、`layer.loadImage` の差し替え + `sys.wait` ループで再生する（`runtime/kag/anim.ts` の `AnimManager`）。`seg=`/`module=` 等の条件分岐を伴うフル .asd 構文は対象外。 |
| `animstop` | ✅ | krkr2doc | 指定レイヤの `[animstart]` ループを停止する。 |
| `ask` | ✅ | sourceforge | `text= var=`。自作の「はい/いいえ」オーバーレイ（player.ts `askYesNo`）。**任意の 1 クリックで必ず閉じる**（「はい」の行に厳密ヒットしなければ既定で「いいえ」扱い）。行位置を厳密ヒットテストすると、呼び出し側の入力座標が分からない自動化（`--autotest` の固定クリック座標等）でハングするため。出典が sourceforge の拡張タグ。 |
| `autowc` | ✅ | krkr2doc | `enabled= ch= time=` で指定文字の後に自動ウェイトを挿入。TS 側 (`printTextWithAutoWait`) で分割 print + `sys.wait` する。 |
| `backlay` | ✅ | krkr2doc | fore→back へレイヤ内容をコピー。tags.ts backlay、api.layer.backlay()。 |
| `bgmopt` | ✅ | krkr2doc | volume= をグローバル BGM 音量（settings.bgmVol、sf.config 永続化）へ反映。volFor() が一元適用するため二重掛けなし。volume 以外の属性は無視。 |
| `button` | ✅ | krkr2doc | `graphic= target= storage= exp= x= y=`。正常/押下/ホバーが横 3 分割された 1 枚画像を切替表示する自作ボタン（`buttons.ts` の `ButtonManager`。op `layer_blit_image` で状態スライスをブリット）。`[s]` 停止中のみ活性。countpage 等の高度な属性は対象外。 |
| `call` | ✅ | krkr2doc | サブルーチン呼び出し。tags.ts call、KagPlayer.pushCall。存在しないシナリオ/ラベルは `jump` と同じ扱い（戻り先は積まれない）。 |
| `cancelautomode` | ✅ | krkr2doc | オートモードを解除する（既存の A キートグルと同じ `mode.auto` フラグを直接 false にする）。 |
| `cancelskip` | ✅ | krkr2doc | スキップモード強制解除。tags.ts cancelskip。 |
| `cancelvideoevent` | ✅ | krkr2doc | slot=0 の未発火 period event を解除し、既存 latch も破棄する。 |
| `cancelvideosegloop` | ✅ | krkr2doc | slot=0 の区間ループを解除し、現在位置から通常終端へ再生を続ける。 |
| `cclick` | ✅ | krkr2doc | `[click]` の常設クリックジャンプフックを解除する。 |
| `ch` | ✅ | krkr2doc | text= の先頭 1 コードポイントのみを印字するエイリアス。サロゲートペア対応。 |
| `checkbox` | ✅ | krkr2doc | `name= x= y=`。`f./sf.` 変数式をクリックでトグルする自作チェックボックス（角丸矩形 + "✓" の text レイヤ）。`[s]` 停止中のみ活性。 |
| `clearbgmlabel` | ➖ | krkr2doc | setbgmlabel の解除。同上、対象外。 |
| `clearbgmstop` | ✅ | krkr2doc | setbgmstop の予約解除。KagPlayer.clearBgmStop（世代カウンタで監視ループも消滅）。 |
| `clearsysvar` | ✅ | krkr2doc | システム変数 (sf) を全消去する。直後に `readLabels`/`settings`（sf.config）既定値・`trail` を再適用する（`resetSysDefaults()`。再適用しないと未読判定やボリューム設定表示が壊れた状態のまま残るため）。 |
| `clearvar` | ✅ | krkr2doc | 通常変数 (f) を全消去。`vars.replaceF({})`。 |
| `clearvideolayer` | ➖ | krkr2doc | videolayer のクリア。同上、代替済みのため対象外。 |
| `click` | ✅ | krkr2doc | `storage= target=`。マウスクリックで target へジャンプする常設フック（player.ts `eventJumps.click`）。`[cclick]` で解除。フックは常にジャンプで、`[jump]` タグと同じくメッセージを消す。 |
| `clickskip` | ✅ | krkr2doc | `enabled=`（既定 true）。false の間はクリックによるスキップモード解除を禁止する（S キーでの明示解除は可能）。 |
| `close` | ✅ | krkr2doc | アプリケーション終了。tags.ts close → `KagPlayer.quitGame()`（読み終えたラベル区間を既読にして sf を保存してから `api.sys.quit()`）。 |
| `cm` | ✅ | krkr2doc | 全メッセージレイヤをクリア。tags.ts cm → `clearAllMessages()`。`ct`/`er` とは別実装（既定 1 レイヤ構成では見た目は同じ）。 |
| `commit` | ✅ | krkr2doc | フォーカス中の `[edit]` の内容を変数へ確定する（`ButtonManager.commitEdit`）。 |
| `copybookmark` | ✅ | krkr2doc | `src= dest=`（save/load タグと同じ `save{N}` 命名のスロット番号）。`sys.saveRead`/`sys.saveWrite` でスロット間コピー。`[disablestore]` 中は禁止。 |
| `copylay` | ✅ | krkr2doc | `srclayer= destlayer= srcpage= destpage=` でレイヤ間コピー。op `layer_copy`（`Scene::copy_layer`）。z・進行中アニメーションはコピー対象外。コピー先がメッセージレイヤの場合は表示位置を変えず内容だけをコピーし（`copy_position` なし）、ホバー/リンク判定用ミラーは同期されない（次の cm/er まで無効）。一般レイヤ間のコピーは位置もコピーする。 |
| `ct` | ✅ | krkr2doc | 全メッセージレイヤをクリアし、カレントを message0/fore へ戻す。tags.ts ct → `clearAllMessages()` + `current.index=0`。 |
| `ctimeout` | ✅ | krkr2doc | `[timeout]` の予約を解除する。 |
| `current` | ✅ | krkr2doc | `layer= page=` でカレントメッセージレイヤを切替。以後の文章表示・cm 以外のメッセージ操作はカレントに作用。page= は受理するが見た目には影響しない（テキストレイヤは常に fore 描画）。 |
| `cursor` | ➖ | krkr2doc | マウスカーソル画像の切替。ヘッドレス検証（cargo test / --autotest）では見えず実利が薄いため対象外。 |
| `cwheel` | ✅ | krkr2doc | `[wheel]` の常設ホイールジャンプフックを解除する。 |
| `deffont` | ✅ | krkr2doc | `resetfont` の戻り先デフォルト値を更新（`face=` を含む）。tags.ts deffont。 |
| `defstyle` | ✅ | krkr2doc | `resetstyle` の戻り先を更新。文字装飾の既定値に加え、カレントメッセージレイヤの `align=left/center/right` と `linespacing=`（signed px）の既定値を保持する。現在値は即時変更せず、`resetstyle` で適用する。 |
| `delay` | ✅ | krkr2doc | 文字送り速度設定（nowait/user/固定値）。tags.ts delay。 |
| `disablestore` | ✅ | krkr2doc | `enabled=`（既定 true）。true の間 save/load/tempsave/tempload/store/copybookmark/erasebookmark/goback/gotostart を一時禁止する（`KagPlayer.guardStore()`、warn して no-op）。`[locksnapshot]`（onLabel の自動スナップショット更新の抑制）とは独立で併用できる。 |
| `edit` | ✅ | krkr2doc | `name= length= x= y=`。メッセージレイヤ内の自作テキスト入力欄（独立 text レイヤとして重ね描画）。`[commit]`/Enter で確定。**IME 非対応**（ネイティブ側 (win32.rs) の `WM_CHAR` は変換確定後の 1 文字ずつしか届かないため、変換候補選択中の表示は扱わない）。`[s]` 停止中のみ活性。 |
| `else` | ✅ | krkr2doc | 条件分岐の else 節。tags.ts else → skipToEndif。 |
| `elsif` | ✅ | krkr2doc | 条件分岐の elsif 節。tags.ts elsif → skipToEndif。 |
| `emb` | ✅ | krkr2doc | 式展開結果を本文へ埋め込む。tags.ts emb → vars.evalExpr + printText。 |
| `endhact` | ✅ | krkr2doc | `[hact]` ブロック終端。no-op（本文はそのまま通常の printText 経路で表示・バックログ記録される）。 |
| `endif` | ✅ | krkr2doc | if ブロック終端。tags.ts endif（no-op）。 |
| `endignore` | ✅ | krkr2doc | `[ignore]` ブロック終端。exp= が偽なら通過するだけ（真の場合は `skipToEndignore` が直接ここまで飛ぶため実行されない）。 |
| `endindent` | ✅ | krkr2doc | indent を解除（行頭 x を 0 に戻す）。text.rs の CharControl::IndentClear。 |
| `endlink` | ✅ | krkr2doc | 選択肢リンク終端。tags.ts endlink → KagPlayer.endLink。 |
| `endmacro` | ✅ | krkr2doc | マクロ定義終端。captureMacro が消費するため実行時には来ない。 |
| `endnowait` | ✅ | krkr2doc | 瞬間表示モード解除。tags.ts endnowait。 |
| `endscript` | ✅ | krkr2doc | `[iscript]` ブロック終端。parser.ts が `[iscript]`〜`[endscript]` 間を生テキストとして収集して 1 コマンドへ折り畳むため、実行時には来ない（`macro`/`endmacro` と同型。壊れたスクリプト向けの安全網として no-op ハンドラも登録）。 |
| `entersebuf` | ✅ | sourceforge | 受理して no-op。SE バッファは buf= 指定で動的解決（上限 16 固定確保済み）のため事前確保が不要。出典が sourceforge の拡張タグ。 |
| `er` | ✅ | krkr2doc | カレントメッセージレイヤのみクリア。tags.ts er → `clearMessage()`（カレント版）。`cm`/`ct` とは別実装。 |
| `erasebookmark` | ✅ | krkr2doc | `place=`（`save{N}` スロット）。op `sys.saveDelete`（V8/tsint 両対応）でスロットファイルを実削除する（存在しなければ no-op）。削除後はセーブメニューが「（空きスロット）」表示に戻る。`[disablestore]` 中は禁止。 |
| `erasemacro` | ✅ | krkr2doc | `name=`。`KagPlayer.macros` から該当マクロを削除（`Map.delete`、存在しない名前は無害な no-op）。 |
| `eval` | ✅ | krkr2doc | 式を評価（結果は表示しない）。tags.ts eval → vars.evalStmt。 |
| `fadebgm` | ✅ | krkr2doc | BGM 音量フェード。`time=`（api.audio.fadeTo）。time 省略/0 は即時変更。 |
| `fadeinbgm` | ✅ | krkr2doc | storage= time=(既定1000) loop=(既定true) volume= でフェードイン再生。 |
| `fadeinse` | ✅ | krkr2doc | SE フェードイン再生。buf=(既定0) 対応。 |
| `fadeoutbgm` | ✅ | krkr2doc | BGM フェードアウト停止。tags.ts fadeoutbgm。 |
| `fadeoutse` | ✅ | krkr2doc | SE フェードアウト停止。buf= 対応。 |
| `fadepausebgm` | ✅ | krkr2doc | time= でフェードアウト後に一時停止（stop ではなく再生位置保持）。復帰は [resumebgm]（音量も復元）。 |
| `fadese` | ✅ | krkr2doc | SE を volume= へ time= かけてフェード。buf= 対応。 |
| `font` | ✅ | krkr2doc | 文字装飾状態 (currentFontState: size/bold/color/edgeColor/face) を部分適用。`face=` はそのセグメントだけ基準フォントを差し替える（`TextSegment.font_family`。名前が合う同梱フォントを優先、合わなくても同梱フォントがあればシステムフォントより優先）。`edgecolor=0xRRGGBB` は `TextSegment.edge_color`。tags.ts font、hex カラーは KagPlayer.hexColor。`shadow=` は対象外。 |
| `freeimage` | ✅ | krkr2doc | 画像レイヤ解放。tags.ts freeimage。 |
| `glyph` | ✅ | krkr2doc | `line= fix= left= top=`。クリック待ち記号のカスタム画像（`[l]`/`[p]` の非スキップ・非オート待ちで表示）。line 省略で既定（無表示）に戻す。`fix=false`（既定、KAG3 準拠）はクリック待ち開始時に `api.text.rects` の最終グリフ矩形からペン位置を計算し、その右隣へグリフレイヤを配置する「ペン位置追従」（本文が無い場合はメッセージウィンドウ左上マージン位置へフォールバック）。`fix=true` は固定位置（left=/top= 省略時はメッセージウィンドウ右下）。 |
| `goback` | ✅ | krkr2doc | 直前の `[record]` 位置へ戻るクイックバック。履歴リング (`KagPlayer.trail`、上限 30 件) の末尾を消費（pop）して復元する（`pos.index` による厳密な再開 + カレントレイヤ表示内容の復元。`tempsave` 参照）。記録が無ければ warn。`[disablestore]` 中は禁止。`trail` は `[save]`/`[load]` をまたいでセーブデータへ永続化される。`[startanchor]`/`[gotostart]` とは独立。 |
| `gotostart` | ✅ | krkr2doc | `[startanchor]`（既定 enabled=true）で記録した専用アンカースロット（完全スナップショット）へ戻る（消費しない）。`[startanchor enabled=false]` はアンカーを破棄する。アンカー未設定なら warn。`[disablestore]` 中は禁止。`[record]`/`[goback]` の trail とは独立。 |
| `graph` | ✅ | krkr2doc | `storage=` でメッセージ内インライン画像（1 グリフ扱い: advance=画像幅、ベースライン下端揃え、行高は不変ではみ出し許容）。`TextSegment.inline_image` + `TextEngine` 画像キャッシュ。ファイル I/O は `EngineState::text_print` 側で行い、text.rs は assets 非依存。 |
| `hact` | ✅ | krkr2doc | 簡易対応: テキストのみバックログへ記録される（本文は通常の printText 経路を通る）。クリッカブルなアクション自体は非対応（インスタンスごと初回のみ warn。`button`/`link` で代替可能）。 |
| `hch` | ✅ | krkr2doc | 縦中横。縦書きモード自体が無いため**平文フォールバック**（`text=` をそのまま印字、インスタンスごと初回のみ warn ログ）。 |
| `hidemessage` | ✅ | krkr2doc | 全メッセージレイヤを一時非表示。次の左クリックで復帰（右クリック非表示と同じ `msgVisible` フラグを共有、名前欄プレートも連動）。 |
| `history` | ✅ | krkr2doc | バックログ記録の on/off。tags.ts history → backlogEnabled。 |
| `hr` | ✅ | krkr2doc | 現在の段落を確定してからバックログへ区切り線（罫線文字列）を 1 エントリとして追加する（`KagPlayer.insertBacklogRule()`）。 |
| `if` | ✅ | krkr2doc | 条件分岐開始。tags.ts if → vars.evalExpr + skipToNextBranch。 |
| `ignore` | ✅ | krkr2doc | `exp=` が真ならブロックを `[endignore]` まで読み飛ばす（`skipToNextBranch` と同型の走査。`if`/`ignore` を同じ depth に含める入れ子カウント、純関数 `scanIgnoreBlock`）。KAG3 本来の「入力の一時無視」ではなく「条件付きスキップブロック」として動く。 |
| `image` | ✅ | krkr2doc | 画像レイヤへ画像を読み込み・配置。tags.ts image。`clip=`（`"x,y,w,h"` 形式、`extract_region` で部分矩形を抽出）・`flipud=`（上下反転）・`fliplr=`（左右反転）・`grayscale=`（グレースケール化、ITU-R BT.601 近似係数）に対応。いずれか指定時のみ拡張ロード `layer.loadImageEx`（op `layer_load_image_ex`）を使い、未指定時は `layer.loadImage`。適用順は clip 抽出 → fliplr → flipud → grayscale。 |
| `indent` | ✅ | krkr2doc | 現在のペン x を以降の折返し行頭として記憶。text.rs の CharControl::IndentSet。 |
| `input` | ✅ | krkr2doc | `title= prompt= initial= name=`。自作モーダルテキスト入力（player.ts `openInputDialog`）。**任意のクリックでも「現在の内容で確定」扱いにする**（`--autotest` 等、位置を把握しない自動クリックでもハングしない）。IME 非対応は `edit` と同様。 |
| `iscript` | ✅ | krkr2doc | `[iscript]`〜`[endscript]` 間の生テキストを 1 コマンドとして収集（parser.ts）し、実行時に `vars.evalStmt`（`new Function` 相当）で **TS として評価**する（TJS 互換ではない）。V8/tsint 両エンジンで同一の経路。既存の `eval`/`emb` タグと同じ信頼モデル（シナリオ作者を信頼）。 |
| `jump` | ✅ | krkr2doc | シナリオジャンプ。tags.ts jump → requestJump。存在しないシナリオ/ラベルへの jump/call は error ログ + メッセージ窓に「シナリオ 'x.ks' が見つかりません」等を出してクリック待ち→その位置で停止（`[s]` 相当、メニューからのロード等で再開可）。次のコマンドへ落下実行しない。 |
| `l` | ✅ | krkr2doc | 行末クリック待ち（改行なし）。tags.ts l → waitAdvance。 |
| `laycount` | ✅ | krkr2doc | `messages=N` でメッセージレイヤ数を変更（既定 1、**上限 8** にクランプ）。減分時にカレントが範囲外になると message0 へ戻る。 |
| `layopt` | ✅ | krkr2doc | `layer= page= visible= opacity= left= top= index=`。メッセージレイヤ/前景レイヤ両対応（メッセージレイヤ名にマッチしなければ前景レイヤの汎用プロパティ設定にフォールバック）。`autohide` は対象外。page= はメッセージレイヤに対しては効かない（fore 描画固定）。 |
| `link` | ✅ | krkr2doc | 選択肢リンク開始。tags.ts link → beginLink。 |
| `load` | ✅ | krkr2doc | `place= ask=`。`place` を `save{N}` スロット名へマップし、`KagPlayer.load()` を呼ぶ（F9/メニューと共通経路）。`ask=true` は `askYesNo` で確認してから実行。`[disablestore]` 中は禁止（`load()` 自体にガードを内蔵し、F9/メニュー経由も含めて禁止される）。 |
| `loadplugin` | ➖ | krkr2doc | Kirikiri プラグイン (.dll) 機構。Noiria は TS の import 機構が上位互換のため対象外。 |
| `locate` | ✅ | krkr2doc | 現在のペン位置 (x, 任意で y) を直接指定。text.rs の CharControl::Locate（制御専用セグメント）。 |
| `locklink` | ✅ | krkr2doc | リンク・ボタン/チェックボックス・クリックによる文章送りを一括ロックする（`KagPlayer.linksLocked` + `ButtonManager.globalLocked`）。Enter/Space キーでの送りは引き続き有効。 |
| `locksnapshot` | ✅ | krkr2doc | `onLabel()` の自動スナップショット更新（F5/メニュー保存が使う `this.snapshot`）を凍結する。`[unlocksnapshot]` で解除。`[disablestore]` とは独立。 |
| `macro` | ✅ | krkr2doc | マクロ定義開始。tags.ts macro → captureMacro。 |
| `mapaction` | ➖ | krkr2doc | クリッカブルマップの領域アクション定義。同上、button/link で代替。 |
| `mapdisable` | ➖ | krkr2doc | クリッカブルマップの無効化。同上、button/link で代替。 |
| `mapimage` | ➖ | krkr2doc | クリッカブルマップ画像 (.ma 形式) の読み込み。button/link で代替可能なため対象外。 |
| `mappfont` | ➖ | krkr2doc | プリレンダリング済みフォントデータの管理。Noiria は自作ラスタライザ (font/raster) で都度ラスタライズするため不要。 |
| `move` | ✅ | krkr2doc | レイヤ位置/不透明度アニメーション。tags.ts move（KAG 準拠の accel 符号）。`path=(x1,y1,o1)(x2,y2,o2)...` の複数区間を `Scene::Waypoint`/`tween_queue` で継ぎ目なく連結する。`spline=false`（既定）は折れ線、`spline=true` は現在位置を先頭点とする KAG `SplineMover` 互換の自然三次スプライン（指定点は最低 2 点）で x/y を補間する。opacity は省略可（直前値を継承）かつ spline 時も線形補間。`time=` は総時間として、呼出時に native が採取した実効位置から各区間の幾何距離（x/y のユークリッド距離）へ比例配分し、距離 0 の path は均等割りへフォールバックする。`accel=` は全区間へ一律適用。新しい move とスナップショット復元は進行中 path の残区間を破棄する。 |
| `nextskip` | ✅ | krkr2doc | 次の `[l]`/`[p]`/`[s]` の待ちを 1 回だけスキップモードで消費するワンショット指定（`mode.skip` を立て、待ちの消費後に自動で戻す）。 |
| `nowait` | ✅ | krkr2doc | 瞬間表示モード。tags.ts nowait。 |
| `openvideo` | ✅ | krkr2doc | `slot=0 layer= storage= loop=`。動画を開くだけで再生・先頭フレーム表示のどちらも行わない（`EngineState::video_open`、`playvideo` が使う `prepared` スロットへ格納）。`videos.prepared` は `videos.current`（再生中）とは別の単一スロット。 |
| `p` | ✅ | krkr2doc | 改ページクリック待ち。tags.ts p → waitAdvance（自動クリアはしない。明示的に cm/ct/er が必要）。 |
| `pausebgm` | ✅ | krkr2doc | BGM 即時一時停止（mixer の paused、再生位置保持）。 |
| `pausevideo` | ✅ | krkr2doc | `slot=0`。再生中の動画をその場で一時停止する（再生位置保持）。`EngineState::video_pause`（`VideoHandle.paused` フラグ、再生スレッドはフレームを進めず 30ms 間隔でポーリングし続ける）。 |
| `pimage` | ✅ | krkr2doc | `layer= page= storage= clip=（または KAG3 標準の sx=/sy=/sw=/sh=） dx=/x= dy=/y=`。画像レイヤに部分画像（clip/sx.. 省略時は全体）を (dx, dy) を左上として重ね描画する（`layer_blit_image` op を共用）。`sx=/sy=/sw=/sh=` は `clip=` の別名（`clip=` が指定されていればそちらを優先）。dx=/dy= の意味付けはこのエンジン独自の解釈。 |
| `playbgm` | ✅ | krkr2doc | BGM 再生。tags.ts playbgm。 |
| `playse` | ✅ | krkr2doc | SE 再生。`buf=`（0..15、既定 0）でチャンネル "se0".."se15" を選び、多重再生できる。 |
| `playvideo` | ✅ | krkr2doc | `slot=0 layer=`。`storage=` 省略時は `[openvideo]`/`[preparevideo]` で準備済みの動画（`prepared`）の再生を開始する（`EngineState::video_play_prepared`）。`storage=` 指定時は `[video]` タグと同じ即時再生（`api.video.play`）。可変解像度 VP9 は表示フレームごとの寸法でレイヤへ反映する。 |
| `position` | ✅ | krkr2doc | メッセージウィンドウの位置・サイズ変更。`layer=`（対象レイヤ指定、省略時カレント）と `visible=` に対応。サイズ変更時は非カレントの対象レイヤも即時再配置する。カレントレイヤは文字送り中なら reveal を保持して再配置し、完了後は hover 色を反映する。名前欄はどちらでも更新する。`page=` は受理するが見た目には効かない（テキストレイヤは fore 描画固定）。`frame=`（窓サイズ一致の 1 枚画像を窓の背景にする。9-slice ではない。`/` を含まなければ `assets/fg/` 配下。`frame=""` で解除。指定中は窓の地色（`color`）は描かず画像が背景になる。窓と一体で、右クリック/`[hidemessage]`/`visible=false` で隠れ、設定の「窓の濃さ」は画像の不透明度に掛かる）、`color=0xRRGGBB`（地色。アルファは `opacity=` か既存値のまま）、`marginl=`/`margint=`/`marginr=`/`marginb=`（本文の余白。右/下を省略すると左/上と同じ）に対応。`framekey=`・`vertical=` は未対応。 |
| `preparevideo` | ✅ | krkr2doc | `slot=0 layer= storage= loop=`。`storage=` 指定時は動画を開き、省略時は既存の `prepared` を使う。現在の開始フレームを自身の寸法で表示し、同じ位置へ戻して再生開始位置を保持する。 |
| `ptext` | ✅ | krkr2doc | `layer= page= text= x= y=` で任意レイヤへ直接テキスト描画（既存 text ops と `locate` 制御トークンを流用）。ホバー/リンク用ミラー (segs) には載らず、バックログにも記録しない。 |
| `quake` | ✅ | krkr2doc | 画面揺れ。tags.ts quake → api.sys.quake。 |
| `r` | ✅ | krkr2doc | 改行。tags.ts r → KagPlayer.newline。 |
| `rclick` | ✅ | krkr2doc | `enabled= jump= call= storage= target=`。右クリック動作のカスタム。属性なしの `[rclick]` は既定（全メッセージレイヤ表示トグル）へ戻す。`enabled=false` で無効化、`jump=true`/`call=true` で `storage=`/`target=` へのジャンプ/コールに差し替え。`call=true` は表示中のメッセージを消さず、サブルーチンが消しても `[return]` で元の表示を復元し、右クリック時に `[l]`/`[p]`/`[s]` で待っていたならその待ちへ戻る（マクロ内の待ちは待ちの直後へ戻る）。`jump=true` は `[jump]` と同じくメッセージを消す（KAG3 本家はフックのジャンプでメッセージを消さないが、このエンジンの `[jump]` タグに揃えている）。 |
| `record` | ✅ | krkr2doc | 現在位置（正確な pc、カレントレイヤの表示内容込み）を履歴リング (`KagPlayer.trail`、上限 30 件) へ積む明示記録。KAG3 本来の「操作列の記録」ではなく「巻き戻し用スナップショットの記録」で、`[goback]` が使う。`[disablestore]` の影響は受けない（メモリ操作のみでディスクに触れないため）。`trail` は `[save]`/`[load]` をまたいでセーブデータへ永続化される。 |
| `resetfont` | ✅ | krkr2doc | currentFontState を fontDefaults へリセット。tags.ts resetfont。 |
| `resetstyle` | ✅ | krkr2doc | `currentFontState` を `styleDefaults` へ戻し、カレントメッセージレイヤの行揃え・行間もそのレイヤの `defaultLineStyle` へ戻す。既存本文があれば、その場で全文を新しい行設定へ再配置し、進行中の文字送り状態は保持する。 |
| `resetwait` | ✅ | krkr2doc | wait 基準時刻のリセット。`[wait mode=until]` が無いため**基準時刻（`KagPlayer.waitBaseMs`）の保存のみ**で、他に参照箇所はない。 |
| `resumebgm` | ✅ | krkr2doc | 一時停止した BGM の再開。fadepausebgm 後は本来音量へ復元してから再開。 |
| `resumevideo` | ✅ | krkr2doc | `slot=0`。一時停止した動画の再開（`EngineState::video_resume`、`paused` フラグを false に戻す）。 |
| `return` | ✅ | krkr2doc | call/macro から戻る。tags.ts return → popReturn。 |
| `rewindvideo` | ✅ | krkr2doc | `slot=0`。再生中/一時停止中または準備済みの動画を 0-based フレーム 0 へ戻す。`VideoSource::seek_frame(0)` と同じ厳密シーク経路を使う。 |
| `ruby` | ✅ | krkr2doc | ルビ。次の 1 回の printText にのみ乗る（pendingRuby）。行送りは一律 +ruby_extra、セグメント途中の折返しは先頭文字基準の簡易対応。 |
| `s` | ✅ | krkr2doc | スクリプト停止（次のジャンプ要求まで待機）。tags.ts s → waitForJump。 |
| `save` | ✅ | krkr2doc | `place= ask=`。`place` を `save{N}` スロット名へマップし、`KagPlayer.save()` を呼ぶ（F5/メニューと共通経路）。`ask=true` は `askYesNo` で確認してから実行。`[disablestore]` 中は禁止（`save()` 自体にガードを内蔵し、F5/メニュー経由も含めて禁止される）。 |
| `seopt` | ✅ | krkr2doc | volume= をグローバル SE 音量（settings.seVol）へ反映（bgmopt と同方式）。再生中 SE には遡及しない（次回再生から）。 |
| `setbgmlabel` | ➖ | krkr2doc | BGM のループ区間ラベル設定。自作 OGG/Vorbis デコーダは .sli 等のループチューナ形式に非対応のため対象外。 |
| `setbgmstop` | ✅ | krkr2doc | BGM 演奏終了（非ループ自然終端）時に storage=/target= へジャンプ予約。明示 stop では発火しない。--autotest では音声スレッド不在のため発火しない（受理のみ）。 |
| `showhistory` | ✅ | krkr2doc | 既存の `openBacklog()`（H キー/ホイール操作と同じ実体）をタグから呼ぶ。 |
| `startanchor` | ✅ | krkr2doc | `enabled=`（既定 true）。実行時点の完全スナップショット（`KagPlayer.makeFullSnapshot()`）を専用アンカースロットへ記録する。`[gotostart]` はここへ復帰する。`enabled=false` はアンカーを破棄する。 |
| `stopbgm` | ✅ | krkr2doc | BGM 停止。tags.ts stopbgm。 |
| `stopmove` | ✅ | krkr2doc | move アニメーションの途中停止。`api.layer.moveSkip()`（`Scene::skip_all_tweens`）を使い、全レイヤの move を目標値（`path=` の場合は最終区間の値）で即完了させる。 |
| `stopquake` | ✅ | krkr2doc | quake の途中停止。op `op_quake_stop`（`EngineState::quake_stop` が `scene.quake` を即座に `None` へ）。 |
| `stopse` | ✅ | krkr2doc | SE 停止。`buf=` 対応。 |
| `stoptrans` | ✅ | krkr2doc | trans の途中停止。`api.trans.skip()`（`trans_skip`）と同義。 |
| `stopvideo` | ✅ | krkr2doc | `slot=0`。動画再生を同期的に inactive にし、旧 worker の描画・イベントを世代で遮断する。 |
| `store` | ✅ | krkr2doc | `place=`。変数 (f) のみを `store{N}` スロットへシリアライズ保存する（レイヤ/BGM/位置等を含む `save` とは別粒度）。対応する restore タグは無く、write-only ユーティリティ。`[disablestore]` 中は禁止。 |
| `style` | ✅ | krkr2doc | `font` と同じ `currentFontState` を操作するエイリアス（`edgecolor=` 含む）。`align=left/center/right` は折返し・改行後の各 visual line を独立して整列し、`linespacing=` は既定行送り (`fontSize × 1.6`) に signed px で加算する（実効値は最低 1px）。行設定はメッセージレイヤ別の単一状態で、変更時はそのレイヤの既存本文を即時に全文再配置する。専用 reflow はラスタと追記用 glyph count だけを更新し、進行中の文字送り状態を保持する。`cm`/`er` ではリセットしない。`[locate]` を含む行は指定した絶対 x を保つため整列しない（`indent` は通常どおり整列）。非有限値・単精度範囲外を含む不正値は warn して無視する。 |
| `tempload` | ✅ | krkr2doc | `place=`（既定 0）。place>=0 はディスクの `"temp{place}"` スロット（`sys.saveRead`）から、負数は `KagPlayer.tempSlots`（メモリ上のみの Map。KAG3 で負の place がメモリ専用スロットを指す慣習）から復元する。復元前に進行中のレイヤ移動と残り path を破棄する。BGM の再生位置と pause 状態も復元する。データが無ければ warn。`[disablestore]` 中は禁止。 |
| `tempsave` | ✅ | krkr2doc | `place=`（既定 0）。`makeFullSnapshot()`（位置 `pos.index` + カレントレイヤの表示内容 `curSegs`/`curText` + BGM の `positionMs` を含む完全スナップショット）を保存する。place>=0 はディスクの `"temp{place}"` スロット（`sys.saveWrite`、通常セーブ `"save{N}"` とは別プレフィックスでセーブメニューには混ざらない）へ、負数は `KagPlayer.tempSlots`（メモリ上のみの Map）へ。位置が無い旧セーブは 0ms から再開する。`[disablestore]` 中は禁止。 |
| `timeout` | ✅ | krkr2doc | `time= storage= target=`。KAG3 準拠のクリック待ちタイムアウト（`KagPlayer.setTimeoutJump`）: time ms 経過してもクリック待ち（`waitAdvance`/`waitForJump`、`[l]`/`[p]`/`[s]`）中でなければジャンプせず、満了を記録するだけにする。次にクリック待ちへ入った時点で即発火し、1 回発火型として自動解除される（`[ctimeout]` を待たない）。クリックで待ちが解決されてもタイマー自体は解除されない（次の待ちで再び満了していれば発火する）。`[ctimeout]` で明示的に解除できる。メニュー/バックログ/モーダル表示中の時間は数えない。 |
| `title` | ✅ | krkr2doc | ウィンドウタイトル設定。tags.ts title → api.sys.title。 |
| `trace` | ✅ | krkr2doc | `exp=` を評価して `api.sys.log` へ出力する（`emb` の表示版と同じ経路、表示はしない）。 |
| `trans` | ✅ | krkr2doc | トランジション開始（crossfade/universal/scroll）。tags.ts trans。`method=scroll`: `from=`（left/right/top/bottom、既定 left）で新ページが入ってくる辺を指定する `TransMethod::Scroll`（`Pixmap::scroll_from`）。`stay=`（stayfore/staynone/staybase 相当）は受理するが、合成は常に画面全面を覆う不透明フレーム同士のブレンドのため描画上は区別しない（旧ページは常にその場に留まり新ページに覆われる 1 通りの見た目のみ）。`layer=`（真のレイヤ単位トランジション）は対象外で、受理して全画面トランジションにフォールバックし、`KagPlayer` インスタンスごとに初回だけ warn する。 |
| `unlocklink` | ✅ | krkr2doc | `[locklink]` の解除。 |
| `unlocksnapshot` | ✅ | krkr2doc | `[locksnapshot]` の解除。 |
| `video` | ✅ | krkr2doc | 動画レイヤ再生。tags.ts video（自作 MJPEG/VP9(IVF) デコーダ、Windows は `codec/mf_video.rs` にもフォールバック）。0-based `frame=` / ms 単位 `position=` の厳密 seek（両方指定時は frame 優先）と `slot=0`。storage 省略時は current/prepared の位置だけを変更する。可変解像度 VP9 は各表示フレームの寸法でレイヤを差し替える。 |
| `videoevent` | ✅ | krkr2doc | `slot=0 frame=N`。指定表示フレーム N の描画時に period event を 1 回発火し、自動解除する。 |
| `videolayer` | ➖ | krkr2doc | 動画の出力先レイヤ切替。Noiria は video タグの layer= 属性で代替済み。 |
| `videosegloop` | ✅ | krkr2doc | `slot=0 start= end=`。`[start,end)` を反復し、end-1 表示後に start へ戻って segLoop event を発火する。負数・非整数・start>=end は warn + no-op。VP9/MF は rewind + decode-forward のため遠い区間の反復コストが大きい。 |
| `wa` | ✅ | krkr2doc | `layer=`。`[animstart]` のフレームアニメーションが停止する（`[animstop]`、または `loop=false` の .asd を最後まで再生し終える）まで待つ。`KagPlayer.waitWhile()` 経由。 |
| `wait` | ✅ | krkr2doc | 時間待ち。tags.ts wait → KagPlayer.wait。メニュー/バックログ/モーダル表示中の時間は数えない（閉じたら残りを待つ）。オート待ち・`[timeout]` も同様。 |
| `waitclick` | ✅ | krkr2doc | 左クリックを 1 回待つだけ（`api.waitClick()` を再利用）。文章送りの完了状態や skip/auto モードには影響しない。 |
| `waittrig` | ✅ | krkr2doc | `name=`。指定名のトリガ発火まで待つ（`KagPlayer.waitTrigger`）。発火は KAG3 準拠の `[eval exp="kag.trigger('name')"]`（`kag` は `evalExpr`/`evalStmt` の第 3 引数として渡される KagPlayer インスタンス）から行う。`[eval exp="sys.player.trigger('name')"]`（`sys.player` も同じインスタンス）でも発火できる。 |
| `wb` | ✅ | krkr2doc | BGM フェード完了待ち。canskip=(既定true) でスキップ中は即抜け。`--autotest` では isFading が常に false のため即抜け。 |
| `wc` | ✅ | krkr2doc | `n=` 文字分の時間待ち（n × 1000/現在cps ms、cps=0 なら待ちなし）。クリック待ちは伴わない。 |
| `wf` | ✅ | krkr2doc | SE フェード完了待ち。buf=/canskip= 対応（wb の SE 版）。 |
| `wheel` | ✅ | krkr2doc | `storage= target=`。ホイール入力で target へジャンプする常設フック（player.ts `eventJumps.wheel`。既定のホイール上=履歴表示より優先）。`[cwheel]` で解除。 |
| `wl` | ✅ | krkr2doc | BGM 演奏終了待ち（非ループ再生の自然終端）。canskip= 対応。再生中でなければ即完了（`--autotest` のハング防止フォールバック兼用）。ループ再生中に置くと実再生では永久待ち（KAG3 同様）。 |
| `wm` | ✅ | krkr2doc | move 完了待ち。tags.ts wm → waitMove。 |
| `wp` | ✅ | krkr2doc | `slot=0 for=loop\|period\|prepare\|segLoop` の latch を待つ。for 省略は any。停止・未再生時は即時復帰し、再生世代が変わった待機も旧イベントを新再生へ持ち越さず終了する。 |
| `wq` | ✅ | krkr2doc | quake 完了待ち。tags.ts wq。 |
| `ws` | ✅ | krkr2doc | SE 再生完了待ち。`buf=` 対応。tags.ts ws → api.audio.waitEnd。 |
| `wt` | ✅ | krkr2doc | トランジション完了待ち。tags.ts wt → waitTransition。 |
| `wv` | ✅ | krkr2doc | `slot=0`。動画再生完了待ち。停止・未再生時は即時復帰する。 |
| `xchgbgm` | ✅ | krkr2doc | 現 BGM をフェードアウトしつつ新 BGM をフェードイン（storage= time= volume= loop=）。内部チャンネル "bgm" ⇄ "bgm2" のトグルで実現（KagPlayer.bgmCh）。 |

## KAG3 との意味論差異一覧（移植時の注意）

KAG3 のシナリオを移植する際にまず確認する、挙動・解釈が KAG3 と異なる点の集約（詳細は対応表の該当行）。

### 挙動が KAG3 と異なるもの（移植時に書き換え・見直しが必要）

- **`wc`**: クリック待ちではなく「n × 1000/現在cps ms の時間待ち」。
- **`ask`**: 「はい」の行に厳密ヒットしないクリックは**既定で「いいえ」として必ず閉じる**
  （自動化・誤クリック時にハングしない設計を優先）。
- **`ignore`**: 「条件付きスキップブロック」として動く。
- **`clickskip`**: 「クリックによるスキップモード解除の可否」という解釈。
- **`iscript`**: 本文は TJS ではなく **TS として評価**される。
- **`clearsysvar`**: sf 全消去の直後に設定既定値・未読判定を再適用する（壊れた状態を残さない）。
- **`bgmopt`/`seopt`**: `volume=` は**設定メニューと同じグローバル音量**を書き換える
  （プレイヤーの設定値が変わる）。
- **`wl`**: 再生中でなければ即完了（ヘッドレス対応のフォールバック）。ループ再生中の BGM に
  置くと KAG3 同様に永久待ちになる。
- **`rclick jump=true`**: `[jump]` タグと同じくメッセージを消す（KAG3 本家はフックのジャンプでメッセージを消さない）。

### 機能制限（受理するが簡略実装・非対応）

- **`trans`**: `layer=` は全画面トランジションへフォールバック（warn 1 回）。`method=scroll` の
  `stay=` は受理するが描画上の区別なし。
- **`animstart`（.asd）**: 独自の最小サブセット（`セル,graphic,wait` 行 + `loop=`）のみ。
  `seg=`/`module=` 等のフル構文は非対応。
- **`move`**: `path=` は折れ線とスプライン（`spline=true`）に対応。時間配分は区間の距離比例。
- **`glyph`**: `fix=true` は固定位置、`fix=false`（既定）はペン位置追従。
- **`hch`**: 縦中横は平文フォールバック / **`hact`**: テキストのみ記録（アクション非対応）。
- **`edit`/`input`/`ask`**: 自作オーバーレイで IME 非対応。
- **`entersebuf`**: 受理して no-op（SE バッファは `buf=0..15` を動的解決）。
- **`pimage`**: `dx=/dy=` の意味付けはエンジン独自解釈（`sx=/sy=/sw=/sh=`/`clip=` はコピー元矩形として KAG3 互換）。
- **`font`**: `shadow=` は対象外。`face=` はセグメント単位の family 指定（ゲーム同梱フォントがあれば
  family 名が一致しなくても同梱フォントがシステムフォントより優先。`face=user`/空指定は既定へ戻す）。
  OpenType/CFF（`.otf`・'OTTO' の `.ttf`）は非対応で、起動時に error ログを出して無視する。
- **メッセージレイヤの `page=`**: `current`/`position`/`layopt` とも受理のみで描画に影響しない。
- **`store`**: 対応する restore タグは無い（write-only）。

## Noiria 独自拡張タグ（KAG3 標準には無い）

上記の対応表には含めない、Noiria 固有の拡張タグ。

| タグ | 概要 |
| --- | --- |
| `playvoice` | ボイスチャンネルでの音声再生（次の行/ページへ送る操作（クリック/Enter/スキップ送り）で自動停止。オート送りはボイス終了を待ってから待ち時間を数える。`stopvoice` とペア。Noiria は明示タグとして独立させている）。 |
| `stopvoice` | ボイス再生停止。 |
| `autowait` | オートモードの待ち時間（ms）を直接指定するタグ（KAG3 標準の相当タグは設定 UI 経由が一般的）。 |
| `screenshot` | セーブサムネイル用スクリーンショットを明示的に撮る。 |
| `name` | 名前欄プレートの表示/非表示切り替え（`[cm]`/`[er]` では維持され、明示的に変えるまで残る Noiria の慣習）。 |
| `sysbar` | `visible=false/true`。`KagOptions.systemButtons` で常設したシステムボタンの表示を切り替える（タイトル画面で隠す用。ロードすると表示に戻る）。 |
| `titlescreen` | `KagOptions.ui: "modern"` と `KagOptions.titleScreen`（ロゴ・サブタイトル・メニュー項目）で宣言した専用タイトル画面を出し、項目が選ばれるまで止まる（`[s]` と同じくジャンプ要求で進む）。classic では未対応（warn して `[s]` として動く）。項目の `action`（continue/gallery/config/exit）と `target`/`storage`/`exp` は `docs/runtime-ui.md`「モダン UI」。 |
| `autosave` | `enabled=false/true`。選択肢（リンクのある `[s]`）での自動保存（スロット `auto`）の有効/無効（タイトル画面で止める用。ロードすると有効に戻る）。 |

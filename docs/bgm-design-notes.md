# BGM 合成の設計ノート

`crates/noiria-tools/src/synth.rs`（sample 用 3 曲）と `synth/demo.rs`（デモ用 5 曲）が、外部音源ファイルを一切使わずに
BGM/SE をライセンスフリーで生成する設計の根拠・指標・品質ゲートをまとめる。

## 0. 概要

- **使う部品**: オシレータ（サイン / 三角 / デチューン saw / 2op FM）、声部連結（voice leading）ボイシング、ビブラート、コーラス/アンサンブル（LFO 変調ディレイ）、自作 Schroeder/Freeverb 型リバーブ、1-pole LPF（時間変化するカットオフ対応）、ADSR、補助的なフィードバックディレイ、ソフトクリップ。
- **撥弦**: BGM 本体は全てレガート/持続音で構成し、Karplus-Strong 撥弦は UI クリック SE 専用。
- **ループ**: 曲は 32〜48 秒級のシームレスループ（ステレオ 44.1kHz/16bit）。`fold_tail_into_loop` でループテールを先頭へ折り返し加算し、境界を `taper_loop_seam` で軽くテーパーしてクリックを防ぐ。
- **sample の 3 曲**（`gen-assets` が `games/sample/assets/bgm/` へ生成）:

| ファイル | 曲調 | 構成 |
| --- | --- | --- |
| `bgm/main.wav` | 温かい日常曲 | Am7-Fmaj7-Cmaj7-G7 (BPM90) / 声部連結パッド + レガート 2op FM エレピのメロディ + サブベース。8 小節 × 2 周（2 周目でメロディ輪郭が変化） |
| `bgm/alt_calm.wav` | 静かめ | Cmaj7 系進行 (BPM60) / 厚めのパッド + スローなレガート FM エレピのメロディ中心 |
| `bgm/alt_tension.wav` | 少し緊張感 | Dm-Bb-F-C の短調進行 (BPM100) / 低めベースのオスティナート + 声部連結パッド |

  差し替えは `.ks` 側で `storage=` を変えるだけでよい（例: `games/sample/scenario/first.ks` の `[playbgm storage=main.wav]` を `alt_calm.wav` に変える）。
- **品質ゲート**: ピーク/RMS/ステレオ相関/ループ境界連続性/長さ/DC オフセットなどを `crates/noiria-tools/tests/audio_quality.rs`（sample）と `tests/demo_audio_quality.rs`（デモ）が検証する（`cargo test -p noiria-tools`）。
- **聴感が最終ゲート**: 数値がレンジ内でも聴感の指摘を優先する。リファレンス駆動の指標は「聴感の指摘を数値で再現・防止する」ために使う。

## 1. リサーチ要点

### 1.1 アラーム/通知音の心理音響学

- **ラフネス（roughness）**: 15〜300Hz の速い振幅変調（AM）に対する知覚指標。
  70Hz 付近が最も感度が高く、「ざらつき」「耳障りさ」として知覚され、警告音
  設計で意図的に使われる特性。低め（〜20Hz 未満）では「うなり／脈動
  （fluctuation strength、4Hz 付近が最感度）」として知覚され、これも一定間隔の
  明滅として耳に付きやすい。
  出典: [Roughness | Salford](https://acoustics.salford.ac.uk/psychoacoustics/sound-quality-making-products-sound-better/an-introduction-to-sound-quality-testing/roughness-fluctuation-strength/),
  [John D. Cook: Psychoacoustic roughness](https://www.johndcook.com/blog/2016/03/30/acoustic-roughness/)
- **Patterson の警告音設計論**: 警告音は「pulse（丸い立ち上がり/立ち下がりを
  持つ音波・特徴的なスペクトル）→ burst（一定のリズム・ピッチ輪郭を持つ
  pulse の集合）→ warning（強度/緊急度が変化する burst の集合）」という
  階層構造で作られる。**一定のパルスレート（規則的な繰り返し間隔）で緊急度を
  コード化する**、というのが核心の設計原理。
  出典: [Improving Auditory Warning Design (Edworthy et al.)](https://journals.sagepub.com/doi/10.1177/001872089103300206),
  [Urgency mapping in auditory alarms](https://delftdesignlabs.org/wp-content/uploads/2017/07/127-lesmit.pdf)
- **含意**: 警告音らしさは「短い音」だけが原因ではない。**一定間隔で規則的に
  繰り返すパルス**（＝ディレイ/エコーの周期的タップ、一定拍のアルペジオの
  単発撥弦、静的なデチューンによる一定周波数のうなり）はどれも構造的に
  Patterson の burst 定義と一致し、鳴っている音自体が長くても「規則的な
  ビープの連続」に聞こえ得る。

### 1.2 「楽器らしさ」「暖かさ」の合成技法

- ビブラートは「一定にならない」ことそのものが自然さの手がかり。歌手の
  ビブラートはレート **4.5〜6.5Hz**（平均約 5.4〜5.9Hz）、深さ（extent）は
  中心音高から **±25〜50 セント**程度、かつ**発声開始から少し遅れて始まる
  （onset delay）**——発音直後は素の音程で、時間が経ってから揺れ始める。
  出典: [Vibrato Rate | Voice Science](https://www.voicescience.org/lexicon/vibrato-rate/),
  [Vibrato | Voice Science](https://www.voicescience.org/lexicon/vibrato/)
- コーラス/アンサンブル感は「2 本のノコギリ波をわずかにデチューンし、遅い
  LFO（1Hz 前後、4 秒に 1 周期程度でもよい）で揺らす」ことで作れる。デチューン
  量は絶対 Hz ではなく比率（セント）で考えるべきで、同じセント量でも高い音は
  低い音よりうなりが速くなる（周波数比 2^(cents/1200)）。スーパーソー系は
  7〜20% 程度のユニゾンデトゥーンが実用域、50% を超えると不協和になる。
  出典: [KVR: warm synth pads](https://www.kvraudio.com/forum/viewtopic.php?t=398282),
  [Unison Calculator | CMUSE](https://www.cmuse.org/synth-unison-detune-calculator),
  [Supersaw | Produce Like A Pro](https://producelikeapro.com/blog/supersaw-synth-explained/)
- フィルタのカットオフを**時間変化**させる（ゆっくり開閉する LFO や
  エンベロープ）ことが「静的な音」を脱する主要な手段として繰り返し言及される。
  出典: [SoundOnSound: Creating & Using Synth Pad Sounds](https://www.soundonsound.com/techniques/creating-using-synth-pad-sounds)

### 1.3 リバーブアルゴリズム（Schroeder / Freeverb）

- Schroeder 型は「並列のコムフィルタ群（フィードバック付き遅延線）→ 直列の
  オールパスフィルタ群」という 2 段構成。コムフィルタの遅延長は**互いに素**
  になるよう選ぶ（周期的な色付けの相関を避け、密なエコーにするため）。
  オールパスのフィードバック係数は 0.5〜0.9 程度。
  出典: [Schroeder Reverberators (CCRMA)](https://www.dsprelated.com/freebooks/pasp/Schroeder_Reverberators.html),
  [Schroeder Allpass Sections (CCRMA)](https://ccrma.stanford.edu/~jos/pasp/Schroeder_Allpass_Sections.html)
- Freeverb は「8 本の並列ローパス付きフィードバックコム → 4 本の直列
  オールパス」を L/R それぞれに使い、R 側は全遅延長に一定オフセット
  （stereospread、オリジナル実装で 23 サンプル）を足してステレオ感を作る。
  コムのフィードバック内に 1 次ローパス（damping）を入れ、高域ほど早く
  減衰する自然な残響にする。
  出典: [Freeverb (CCRMA)](https://ccrma.stanford.edu/~jos/pasp/Freeverb.html),
  [Freeverb.h (GitHub)](https://github.com/gburlet/FreeVerb/blob/master/FreeVerb.h)
- 本実装では上記の**構成（並列コム+直列オールパス、コムにローパス、
  互いに素な遅延長、L/R オフセット）だけを踏襲**し、具体的な遅延サンプル数は
  このエンジンのサンプルレート/曲想に合わせて独自に選定した（オリジナル
  Freeverb の定数の丸写しはしていない）。

### 1.4 FM 2op エレピ

- DX7 系の定番エレピ音色は「2 オペレータ・スタック」を複数束ねる構成が基本。
  モジュレータ:キャリア比が整数比（1:1, 1:2 等）だとリード/ベル的な倍音が
  規則的に並び、モジュレータのエンベロープを速い減衰にすると「アタックの
  硬さが減衰とともに丸くなる」エレピ特有の音色変化が出る。
  出典: [MusicTech: FM synthesis basics](https://musictech.com/tutorials/fm-synthesis-basics-dexed/),
  [JonDent: DX7 Algorithms](https://djjondent.blogspot.com/2019/10/yamaha-dx7-algorithms.html)
- 本実装ではキャリア比 1:1、モジュレータのモジュレーション・インデックスを
  ノートオン直後に高く、時間とともに減衰させる 2 オペレータ FM を自作した
  （倍音が時間とともに減っていく＝エレピの特徴的な「立ち上がりは金属的、
  減衰すると丸い」変化を模す）。

### 1.5 音楽理論（声部連結・ボイシング）

- **声部連結（voice leading）**: 共通音は同じ声部に保持する（動かさない）のが
  最も滑らかで、それ以外の声部もできるだけ小さく（2 度・3 度以内で）動かす。
  コードを転回形で選ぶことでこれが可能になる。
  出典: [Wikipedia: Voice leading](https://en.wikipedia.org/wiki/Voice_leading),
  [Berklee Online: Voice Leading Paradigms](https://online.berklee.edu/takenote/voice-leading-paradigms-for-harmony-in-music-composition/)
- **Low Interval Limit**: 低音域で音程を詰めると濁る。低域は広く（オクターブ+
  5 度など）、高域は密に、という「倍音列に似せた」間隔を取るのがセオリー。
  出典: [Low Interval Limits (Funnell Jazz)](https://funnelljazz.eu/wp-content/uploads/2020/12/Low-Interval-Limits.pdf),
  [Low Interval Limits (Robin Hoffmann)](https://www.robin-hoffmann.com/dfsb/low-interval-limits/)
- **ループ BGM の作曲技法**: 「Slow Textures（ゆっくり膨らんで消えるコード/
  音群）」「Repeating Figures」等の技法、8〜16 小節程度のシンプルなループを
  基本に、ループの継ぎ目を意識させない微小な変化を入れる、という指針。
  出典: [Toby Ellis: Looped Linear Music in Video Games](https://tobyellismusic.wordpress.com/2018/10/04/application-composition-of-looped-linear-music-in-video-games-music-sound-studies-reflection-article-2/)

## 2. 設計原則: 何が「アラーム/通知音」に聞こえさせるか

§1 の知見から、次の構造を持つ音は「警告音」に聞こえやすいので BGM では避ける。

1. **一定周期で同じピッチを打ち返す単発フィードバックディレイ**。長く伸ばしたパッドでも、ディレイのタップが規則的に同じピッチを返すと「ピー…ピー…」という規則的な明滅（Patterson の burst）として聞こえる。
2. **固定量・無変調のデチューンと静的なフィルタ**。高い音ほど相対セント量が小さくなり、うなりの速さも一定のままになる。カットオフが発音中に一切動かない音は「安定した音」というアラームの典型になる。
3. **リバーブの無い孤立音**。反射のない音は警告音の典型的特徴。
4. **一定拍の単発撥弦（ノイズバースト励起 → 単調減衰）**。音色を丸めても構造的に pulse の繰り返しになる。
5. **ブロックの平行移動によるコード進行**。声部連結（共通音保持・最小移動・転回形）が無いと機械的で無機質に聞こえる。
6. **グリッドぴったり・同音量のヒューマナイズ無しの発音**。

## 3. 設計方針（実装への落とし込み）

| # | 方針 | 詳細 |
|---|------|------|
| 1 | 自作 Schroeder/Freeverb 系リバーブ | コム 6 本（互いに素な遅延長、各コムにローパスをフィードバック内蔵）+ オールパス 3 本を直列。ウェット 20〜35%。全曲のマスターバスに常時適用し「反射のない孤立音」を作らない |
| 2 | ディレイの周期性を弱める | フィードバックディレイは補助に留めて wet を下げ、リバーブと併用して「一定ピッチの規則的タップ」が単独で目立たないようにする |
| 3 | コーラス/アンサンブル | LFO 変調ディレイ（遅延 8〜25ms、LFO 0.15〜0.6Hz）をパッド/リードに直列適用する |
| 4 | ビブラート | 持続音（パッド・FM リード）に、遅延開始 0.3〜0.5 秒・5〜6Hz・数セントのピッチ LFO を掛ける |
| 5 | ゆっくりした音量/フィルタの揺らぎ | パッドのフィルタカットオフと音量に低速 LFO（0.07〜0.2Hz）を掛け、完全に安定した音を作らない |
| 6 | FM 2op エレピ / 倍音豊富な波形 | リードは `fm_epiano`（キャリア比 1:1、モジュレーション・インデックスが減衰する 2 オペレータ FM）。純三角波・純サインの露出は禁止し、サインはサブベースのみ許可 |
| 7 | 声部連結ボイシング | コード進行を「ボイシング済みの周波数列」で持ち、共通音保持・最小移動・転回形で次のコードへ接続する。低域は広い間隔（Low Interval Limit）、高域は密な間隔にする |
| 8 | ヒューマナイズ | 発音タイミング ±10ms、音量 ±5%、緩やかなピッチドリフトを全声部に付与する |
| 9 | 撥弦を使わない | BGM はレガート/持続音ベースの声部のみで構成する。Karplus-Strong 撥弦は UI クリック SE 専用 |

## 4. 数値ゲート（`crates/noiria-tools/tests/audio_quality.rs`）

全曲が次を満たす: ピーク ≤0.95、RMS -20〜-12dBFS、ステレオ相関 <0.99、ループ境界不連続 <0.02、DC 除去、200ms 窓の無音孤立チェック、高域突出比チェック。
トランジェント（オンセット）検出は次の設計で運用する。

1. **検出窓/閾値は 10ms・+8dB**。パッド/ディレイ/リバーブが常時鳴る構成では背景が無音でないため、20ms 窓では撥弦アタックが背景に埋もれて検出感度が不足する。10ms・8dB は静かな声部の自然な音量変化と区別できるしきい値として実測ベースで決めている。
2. **ループ境界のテーパー（`taper_loop_seam`、先頭/末尾 0.02 秒の無音フェード）は edge guard（±0.05 秒）で検出対象から除外する**。真の無音からの立ち上がりは log スケールで大きな dB ジャンプに見えるが、毎ループ 1 回の安全策で警告音的なパルスではない。
3. **可聴性フロア**: 到達窓レベルがトラック全体のハイパス後 RMS 未満のジャンプは数えない（リードとパッドの同音干渉の谷からの回復が、静かな区間で閾値を超えるのを撥弦アタックと区別するため）。ジャンプ閾値 8dB 自体は固定。
4. **検出器の自己診断は `render_main()` に依存しない**。BGM 本体は撥弦を含まないため、`synth::karplus_strong`（クリック SE 用に残した撥弦関数）を無音区間の後に直接鳴らして検出器単体の健全性を検証する（`transient_detector_catches_plucks_reference`）。
5. **main.wav・alt_calm.wav はオンセット数 0 を要求する**（`main_theme_has_no_transient_onsets` / `alt_calm_has_no_transient_onsets`）。両曲は撥弦を使わずパッド + レガート FM エレピだけで構成する。
6. **alt_tension.wav だけ上限付き（`alt_tension_transient_onsets_bounded`、上限 14）**。この曲は低めベースのオスティナート（ルート/5度の反復）を意図的に持ち、音高変化が 500Hz ハイパス後の実効音圧をなだらかに押し上げる。これは Patterson の警告音が指す「中高音域の孤立した鋭いパルス」とは別種の和声的反復運動なので、ベースの attack 0.06 秒・LPF 650Hz で緩めた上で、残る少数のオンセットは上限付きで許容する。

## 5. リファレンス駆動の帯域/ダイナミクス設計

音を再生して聴けない環境でも設計を検証できるよう、**実在の CC0 BGM を数値解析し、自作曲の指標をリファレンスのレンジ内へ収める**手法を取る。

### 5.1 リファレンス曲と解析ツール

リファレンスは OpenGameArt.org の CC0 楽曲 5 曲（アンビエント 2・町/RPG テーマ 1・ダークアンビエント 1・ソロピアノ 1）。出典 URL・ライセンス・取得手順は `crates/noiria-tools/analysis/refs/SOURCES.md` に記録する。音源は解析専用でゲームアセットには使わず、git にもコミットしない。
OGG は自作 Vorbis デコーダ（`noiria-core::codec::vorbis`）、WAV は自作 WAV デコーダで読む。逆 MDCT が O(n²) の素朴な実装なので、OGG は Ogg ページ境界で先頭約 230KB に切り詰めて解析する。

解析は `crates/noiria-tools/examples/analyze_bgm.rs` + `src/analysis.rs`（radix-2 FFT も自作）。指標は、帯域バランス（低 <250Hz / 中 250-2k / 高 >2kHz のエネルギー比）、スペクトル重心の平均±標準偏差、オンセット密度（スペクトルフラックス、適応閾値）、1 秒窓 RMS 標準偏差（ダイナミクス）、クレストファクタ、L/R 相関、オンセット後 300ms の減衰スロープ（残響感の代理指標）。

### 5.2 リファレンスのレンジ（n=5）

| 指標 | レンジ (min..max) | 平均 |
| --- | --- | --- |
| 低域% (<250Hz) | 2.0 .. 70.5 | 32.2 |
| 中域% (250-2kHz) | 29.4 .. 98.0 | 67.4 |
| 高域% (>2kHz) | 0.01 .. 1.3 | 0.4 |
| スペクトル重心 [Hz] | 235 .. 806 | 466 |
| 重心の変動 σ [Hz] | 58 .. 173 | 111 |
| オンセット密度 [/s] | 0.95 .. 3.28 | 2.30 |
| 1 秒 RMS 変動 σ [dB] | 0.50 .. 3.07 | 1.70 |
| クレストファクタ [dB] | 12.3 .. 16.1 | 14.2 |
| L/R 相関 | 0.15 .. 1.00 | 0.58 |

sample の 3 曲は、これらの指標がレンジ内に収まるようにパラメータを決めている（例外は §6.4 のクレストファクタ）。

### 5.3 曲ごとの設計上の要点

- **alt_tension**: ベースオスティナートが支配的だと低域に偏り（実曲の低域 ≤70.5%、重心 ≥235Hz から外れる）、「こもった静的な電子音」になる。パッドを LPF 1500Hz・レベル 0.60・3.2 小節に強め、1 オクターブ上の薄いダブリングパッド（レベル 0.22、LPF 2200Hz）を足し、ベースを 0.28 に抑えて、低域 67% / 中域 32% / 重心 317Hz とする。重心変動 σ も実曲並みに動く。
- **alt_calm**: 8 秒のコード区間に対しメロディの 2 音が前半に固まり後半がパッドのみになると、1 秒 RMS σ が実曲上限（3.07dB）を超える。hold を 3.4 秒、2 音目の開始を 3.6 拍にして区間全体を覆い、2 音に強弱差（0.50/0.32）を付けて平均を保ったままピークを上げ、リバーブ/ディレイの wet を 0.28/0.16、マスター RMS 目標を -17.5dBFS にして tanh ソフトクリップのピーク潰れを減らす。
- **main**: 全指標がレンジ内。穏やかな BGM は実曲でも高域比が 0.01〜1.3% と小さく、高域の倍音不足は問題ではない。

## 6. うなり（AM: 振幅変調）深度

デチューン/コーラス/音量・フィルタ LFO が作る振幅変調（AM）の深さを数値化し、「うなりが深すぎる」聴感を防ぐ。

### 6.1 測定方法（`crates/noiria-tools/src/analysis.rs`）

1. 50ms 窓・25ms ホップの RMS で振幅包絡 `env`（サンプルレート 40Hz）を作る。
2. `env` に自作 1-pole ローパス（0.3Hz）を通した「トレンド」（曲そのものの強弱変化）を分離し、`env - トレンド` にさらに 1-pole ローパス（8Hz）を通すことで、0.3〜8Hz 帯域（うなり/フラクチュエーション強度の知覚帯域、§1.1）だけを抜き出す。
3. 帯域成分をトレンドに足し戻した包絡を 2.5 秒窓・1 秒ホップでスライドさせ、各窓内の変調指数 m=(max-min)/(max+min) を求める（トレンドが全体ピークから -30dB 以上低い無音に近い窓は除外）。
4. 全窓の m から**中央値**（曲全体の平均的なうなり深さ）と **90 パーセンタイル**（持続和音などで局所的に最も深くうなる瞬間）を `AMmed` / `AMp90` として出す。レンジ超過の判定は、持続区間の局所ピークを拾える p90 を基準にする。
5. 測定手法の健全性は `analysis::am_depth_tests` で検証する（定常音で深度 ≈0、既知の変調指数 0.9・2Hz トレモロで ≈0.9±0.15）。

### 6.2 リファレンスと自作曲の測定値

`cargo run -p noiria-tools --release --example analyze_bgm` で測る。

| 曲 | AM_med | AM_p90 |
| --- | --- | --- |
| ref:AmbientRelaxing(isaiah658) | 0.412 | 0.412 |
| ref:BgmMusic(Tozan) | 0.502 | 0.626 |
| ref:MysticalTown(symphony) | 0.595 | 0.635 |
| ref:DarkShrineLoop(qubodup) | 0.570 | 0.684 |
| ref:EmotionalPiano(extenz) | 0.530 | 0.697 |
| **リファレンスレンジ** | **0.412 .. 0.595**（平均 0.52） | **0.412 .. 0.697**（平均 0.61） |
| own:main.wav | 0.432 | 0.484 |
| own:alt_calm.wav | 0.418 | 0.514 |
| own:alt_tension.wav | 0.484 | 0.636 |

### 6.3 うなりの発生源のパラメータ（`synth.rs`）

ミックス全体の AM 指標では単一パッド声部の機械的な一定周期のうなりが他声部に希釈されて見えるため、**聴感を測定より優先**してうなりの発生源そのものを弱めている。速い（>2Hz）変調はビブラート系として知覚されやすいので優先的に浅くする。どれも 0 にはしない（完全に静的な「テストトーン」へ戻さない）。

| パラメータ | 値 |
| --- | --- |
| パッド saw ペア・デチューン | 0.35 Hz |
| パッド・ビブラート深さ (5.6Hz) | 1.5 セント |
| パッド・フィルタ LFO 深さ (0.11Hz) | ±11% |
| パッド・音量 LFO 深さ (0.17Hz) | ±2.5% |
| コーラス変調ディレイ深さ（全声部共通） | 1〜2.5 ms |
| リード（FM エレピ）・ビブラート深さ (5.4Hz) | 2.0 セント |

### 6.4 per-voice AM ゲートとトレードオフ

- うなりの発生源のパッド 1 声部を裸でレンダリングして測る診断（`analysis::am_depth_tests::pad_voice_am_depth_in_expected_band`。main.wav の Am7 ボイシング・実使用パラメータ・持続部 16 秒）が「聴こえるうなり」に最も近い観測値で、現在の値は AM_med 0.355 / AM_p90 0.547。目標帯は AM_med 0.30〜0.38（リファレンス最小 0.412 のやや下）。
  恒久ゲートは「med > 0.02（うなり消滅 = テストトーン化の禁止）かつ p90 < 0.55（過剰の禁止）」の両側。
- **ミックス全体の AM_med は音楽的フレージングが床になる**（main: 90BPM 4 分刻みメロディ = 1.5Hz、alt_tension: 100BPM 8 分オスティナート = 3.3Hz。どちらも測定帯域 0.3〜8Hz の内側）。この床は実曲の AM と同種の演奏由来の変動なので削らない。削るとリズム/フレーズが平坦化し §5 の帯域/ダイナミクスと衝突する。ミックス全体は 3 曲ともリファレンスレンジ内を維持する。
- **クレストファクタと AM 深度は物理的にトレードオフ**。クレストを上げる操作（メロディ強弱差の深掘り、マスターレベルを下げてソフトクリップを減らす）は 0.3〜8Hz の音量変動、つまりうなり深度を押し戻す。そのため alt_calm のクレストファクタ（11.74dB）はリファレンス下限（12.32dB）を 0.6dB 下回ることを許容する。数値ゲートの RMS/ピーク条件はすべて範囲内。

## 7. デモ（`games/demo`）の BGM 5 曲 + SE 3 本

`crates/noiria-tools/src/synth/demo.rs`（曲・SE）と `synth/demo/inst.rs`（楽器）。sample 用 3 曲の音色系統（2op FM + デチューン saw パッド）は使わない。数値の守りは `tests/demo_audio_quality.rs`（20 件）、測定は `cargo run -p noiria-tools --release --example analyze_demo_bgm`。

### 7.1 要件 → 実装 → 守るテスト

| 要件 | 実装 | テスト |
| --- | --- | --- |
| 機械的・単調にしない（同じフレーズの反復、抑揚なし、歌にならない、を避ける） | 旋律はスコア（`SongSpec`）の A / A' / B 3 部（daily は 4 部）。同一小節・2・4 小節を繰り返さない。フレーズ（4 小節）ごとに息継ぎ、最高音は 1 フレーズ 2 回まで、頂点へ向かう強弱の山、フレーズ末 2 拍で最大 +7% のリタルダンド（`TimeMap`）。旋律の発音 ±12ms・音量 ±10%・音長 ±6%（シード固定）。伴奏型が部ごとに変わる（なし/4 分/8 分の分散和音）。 | `melody_does_not_repeat`（リズム+音高の自己類似 ≤0.5、1/2/4 小節窓）、`melody_phrases_breathe_and_peak_once`、`melody_is_singable`（音域 C4〜E5、2 度進行 ≥40%、3 度以内 ≥85%、5 度超なし、同音連打 ≤2）、`songs_within_reference_ranges`（1 秒 RMS 変動・AM 深度など） |
| 不協和・不安・濁りを出さない | 全曲ダイアトニック。**七の和音は短 7 度が三全音を含む属七を使わず三和音**（V は三和音）。強拍は和声音、経過音は 1 拍以内の調内音のみ。旋律・パッド・ベース・分散和音の同時発音で短 2 度/短 9 度/三全音を作らない（パッドの声部選びが旋律との衝突を罰則に含み、分散和音は衝突する音を除外）。低域（C3 以下）は隣接 5 半音以上。共通音は区間をまたいで伸ばす。ストリングスのデチューン ±6 セント。残響は wet 0.18〜0.24・feedback ≤0.82、フィードバックディレイは使わない。 | `no_clashing_intervals`、`melody_follows_harmony`、`low_register_and_voice_leading`、`strings_detune_is_gentle`、`chord_changes_do_not_smear`（交代直後 0.3〜1.0 秒に「前のコードにだけある音」が残る割合を交代の後半と比べる。残響過多の同曲で閾値を超えることも検査） |
| 音色を安っぽくしない（電子音・オルゴール・こもり/刺さりを避ける） | 旋律・分散和音・ベース = 加算合成ピアノ（弦の非調和性、音域で変わる減衰、高次ほど速い二段減衰、打鍵位置の節、低次の 2 本弦のうなり、ベロシティで変わる明るさ、数 ms の打鍵ノイズ）。和音 = ストリングス（3 本 saw ±6 セント、polyBLEP、声部ごとの遅れビブラート、遅いアタック、2 次ローパス 2kHz + 650Hz のゆるい山）。ベースはピアノ低音。 | `songs_within_reference_ranges`（帯域/重心/高域比/クレスト/AM/L-R 相関/減衰を実 BGM のレンジ内に）、`songs_have_no_harsh_presence_band`（2〜5kHz の 1 窓比率 ≤3.5%。実 BGM の最大 3.9%）、`songs_are_consistent_with_each_other`（曲間の RMS 差 ≤1dB、重心比 ≤1.5）、`songs_not_notification_like`、`songs_transients_are_soft` |

### 7.2 5 曲

| 曲 | 調 / BPM / 長さ | 進行 | 伴奏型（部ごと） | 役割 |
| --- | --- | --- | --- | --- |
| title | G / 78 / 12 小節 37.1s | Gmaj7 Em7 / Cmaj7 Gmaj7 / Am7 D | なし → 4 分 → 8 分 | 静かな期待感（ii-V で冒頭 I へ戻る） |
| daily | D / 104 / 16 小節 37.1s | 1 小節 1 コード D Bm7 G A / D F#m7 G A / G A Bm7 F#m7 / G A Em7 A | 8 分 → 4 分 → 8 分 | 朝の通学路、明るく軽い |
| calm | C / 76 / 12 小節 38.1s | Cmaj7 Am7 / Dm7 G / Em7 Fmaj7 | なし → 8 分 → 4 分 | 放課後の部室、穏やか（IV→I で戻る） |
| tension | Dm / 84 / 12 小節 34.4s | Dm7 Bb / Gm7 Dm7 / Bb A | 4 分 → 4 分 → 8 分 | 雨の木曜。短調、低めの音域（D4〜D5）、旋律は疎でベースをやや強く。不安は進行とテンポで出し、不協和は使わない |
| night | F / 66 / 10 小節 36.5s | Fmaj7 Dm7 / Bb Gm7 / C | 4 分 → 8 分 → 4 分 | 星空の告白、温かい（旋律は F4〜D5、疎） |

### 7.3 限界と運用上の注意

- 現行 5 曲は全指標が実 BGM のレンジ内だが、night のオンセット密度は 0.99/s（下限 0.95）、daily の 2〜5kHz 窓比率は 2.2% など、レンジ端に近いものがある。聴感の最終判断はユーザー。
- ストリングスの音量は小さめ（ピアノの約 -8dB）。前に出すと AM 深度（0.3〜8Hz）がリファレンス下限 0.41 を割る（実測 0.22〜0.36）。「和音の層が薄い」と感じたらこのトレードオフが原因。
- 曲長のゲートは 32〜64 秒。
- 七の和音のうち maj7 は、旋律が根音（C over Cmaj7 など）を使うと短 9 度衝突になるため、旋律が根音を使う箇所では三和音にしている（daily の D/G、tension/night の Bb）。
- `gen-demo-assets` がデモアセット一式（BGM 5 曲・SE 3 本を含む）を書き出す。音声だけを書き直すときは `cargo run -p noiria-tools --release --example gen_demo_audio -- games/demo/assets` を使う。

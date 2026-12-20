# アーキテクチャ・詳細設計書: midiseokey

- **ドキュメントバージョン**: v1.1（外部シニアアーキテクトレビュー指摘・仕様決定反映版）
- **対象PRD**: [docs/prd.md](prd.md) (v1.1)
- **言語 / UI基盤**: Rust (Edition 2024) / `gpui`（Zed リポジトリ検証済みリビジョン固定）
- **対象プラットフォーム**: macOS (Apple Silicon / arm64 最優先) / Windows 10・11 (x86_64)

---

## 1. アーキテクチャ設計原則

[PRD](prd.md) で定義した「スタジオ品質の発音・同期精度」「Ivory等の大型音源＋FXチェーン直結」「OBS配信特化の透過・デュアルウィンドウ」「圧倒的なランタイム軽量性」を実現するため、以下の5原則をシステム全体の不変条件（Invariants）とする。

1. **Real-Time Audio Safety（オーディオスレッドの完全ロックフリー・ゼロアロケーション・異常値防護）**
   - オーディオコールバックスレッド内では、ヒープメモリ確保・解放（`Box::new`, `Vec::push`, `drop`）、ミューテックス待機（`Mutex`, `RwLock`）、ファイルI/O、システムコールを一切禁止する。
   - コールバック冒頭で必ず非正規化浮動小数点数（Denormal）をゼロフラッシュする CPU フラグ（`FTZ / DAZ`）を有効化し、`cpal` の可変バッファ長は事前宣言した固定上限 `MAX_PLUGIN_BLOCK_FRAMES` 以下のサブブロックへ厳密分割して C++ プラグインのバッファ破壊と CPU スパイクを防止する。
2. **Asymmetric Audio/Visual Clock Authority（奏者モニタ最短遅延と配信音ズレゼロの非対称同期）**
   - **ライブ演奏時**: 演奏者は画面を見ず「出音」を聴いて演奏するため、**音声パスは人工遅延ゼロ（次ブロック即時発音）**とし、**映像描画パス側のみ**を「オーディオ出力遅延（バッファ＋OSドライバ遅延＋プラグインPDC）＋OBS微調整オフセット」分だけメモリ上で遅延スケジュールすることで、奏者の低遅延モニタと配信映像の音ズレゼロを物理的に両立する。
   - **SMF再生時**: オーディオハードウェアの累積処理サンプル数を単一マスタークロックとし、先読みタイムライン上で総出力遅延を差し引いて 60〜240fps 描画をサブフレーム一致させる。
3. **Non-Destructive Plugin Arena & Out-of-Process Quarantine（非破壊グラフ更新と検疫スキャン）**
   - 数GBのサンプルを擁する Synthogy Ivory 等の音源インスタンスを再ロード・音切れさせないよう、プラグイン実体はスロットアリーナで保持し、FX追加・並び替え時はルーティング計画（インデックス配列）のみをアトミックに差し替える。ベロシティカーブ変更は独立した `TripleBuffer` で即時更新する。
   - プラグイン一覧のスキャンは別プロセス（`midiseokey --scan-plugin`）で検疫実行し、不良プラグインや iLok 未認証モーダルによるメインアプリの起動遅延・巻き込みクラッシュを遮断する。
4. **`gpui` & OS-Native GPU Unification（`gpui` と同一ネイティブGPU基盤によるゼロコピー描画）**
   - 画面UI・マルチウィンドウ・ライブ描画は **`gpui`**（macOS: Metal + CoreText / Windows: Direct3D 11 + DirectWrite）で統一する。
   - Phase 2 のオフスクリーン動画書き出しも別クレート（`wgpu` 等）の二重導入を避け、各OSの同一ネイティブGPU基盤（Metal / D3D11 ＋ OSフォント描画）からハードウェアエンコーダへ GPU テクスチャをゼロコピー供給する。
5. **Crash-Resilient Recording（プラグインクラッシュからの演奏データ保護）**
   - サードパーティ製プラグインを同一プロセス内で超低遅延駆動しつつ、万が一異常終了しても直前の演奏を失わないよう、MIDI入力は WAL ジャーナルへ逐次フラッシュし、同時録音中の WAV ヘッダサイズも定期チェックポイント更新する。

---

## 2. システム全体構成と Cargo Workspace 設計

責務と依存境界（特にリアルタイム安全性とOS固有FFIの隔離）を明確にするため、Cargo Workspace によるマルチクレート構成を採用する。`gpui` は crates.io ではなく Zed リポジトリの検証済みコミットハッシュ（`rev = "..."`）でピン留めし、計画的なアップデート時のみ追従する。

```text
midiseokey/
├── Cargo.toml                  # Workspace 定義・gpui rev固定・共通 lints 設定
├── assets/
│   └── default_piano.sf2       # 初期同梱の軽量ピアノ SoundFont
├── docs/
│   ├── prd.md                  # プロダクト要件定義書 (v1.1)
│   └── architecture.md         # 本設計書 (v1.1)
└── crates/
    ├── midiseokey/             # [bin] メインアプリ起動、および `--scan-plugin` 検疫スキャナサブコマンド
    ├── msk-core/               # 純粋ドメインモデル（MIDIイベント型、CA-031 CC88統合、テンポマップ、連続VelocityCurve、Oklch色計算、ペダル平滑化、コード判定）
    ├── msk-midi/               # ハードウェアMIDI入出力 (midir + Instant刻印)、遡りリングバッファ、WALジャーナル、SMF読込/書出 (midly)・MIDI Chase計算
    ├── msk-plugin/             # プラグイン抽象、別プロセススキャナ管理、VST3 ホスト (双方向IComponentHandler)、AUv2 ホスト (Mac)、純正GUIネイティブ窓管理
    ├── msk-audio/              # リアルタイムAudioエンジン (cpal + OSネイティブ遅延取得)、サブブロック分割ガード、FTZ/DAZ、非破壊スロットアリーナ、WAV録音タップ
    ├── msk-scene/              # 解像度非依存のビジュアライザ座標・配色投影エンジン (Falling / Rising 共通 VisualizerScene・ライブ描画遅延キュー・HUDレイアウト)
    ├── msk-ui/                 # gpui ベースの全UI・マルチウィンドウ管理・ViewOnly解像度固定・PianoCanvasカスタム描画要素・高PDC警告/LiveバイパスUI
    └── msk-export/             # [Phase 2] 排他グラフ移譲・1x等速/オフラインWAVバウンス、Metal/D3D11ゼロコピーオフスクリーン描画＋MOV(PCM)/MP4(AAC)ハードウェアエンコーダ
```

### クレート間の依存グラフ

```mermaid
flowchart TD
    BIN["midiseokey (bin & --scan-plugin)"] --> UI["msk-ui (gpui)"]
    BIN --> EXPORT["msk-export (Phase 2)"]
    BIN --> PLUGIN["msk-plugin"]
    UI --> SCENE["msk-scene"]
    UI --> AUDIO["msk-audio"]
    UI --> MIDI["msk-midi"]
    UI --> PLUGIN
    EXPORT --> SCENE
    EXPORT --> AUDIO
    EXPORT --> MIDI
    AUDIO --> PLUGIN
    AUDIO --> CORE["msk-core"]
    MIDI --> CORE
    PLUGIN --> CORE
    SCENE --> CORE
```

---

## 3. 技術スタック・主要クレート選定

| 領域 | 採用クレート / OS API | 選定理由・役割 |
| :--- | :--- | :--- |
| **UI / マルチウィンドウ / ライブ描画** | `gpui` (git rev 固定) | Metal (macOS) / Direct3D 11 + DirectWrite (Windows) ネイティブ駆動、`cx.open_window` マルチウィンドウ、`WindowBackgroundAppearance::Transparent` 透過窓、`canvas` + `paint_quad` / `paint_shadows` による角丸バー＆解析的グロウ高速バッチ描画。 |
| **オーディオ I/O & 遅延取得** | `cpal` (`asio` 有効) + OS ネイティブ補助 API | `cpal` でストリーム駆動しつつ、`cpal` 単体では取れないハードウェア遅延（macOS `CoreAudio` `DeviceLatency`/`SafetyOffset`、Windows `ASIOGetLatencies` / `IAudioClient::GetStreamLatency`）をネイティブ FFI で直接取得して自動 A/V 同期精度を担保。 |
| **MIDI ハードウェア I/O** | `midir` | CoreMIDI (macOS) / WinMM (Windows) 対応。WinMM の `1ms` タイムスタンプ粒度・エポック差異を避けるため、コールバック突入直後に共通の `std::time::Instant` 単調クロックを刻印する。 |
| **SMF (`.mid`) 解析・生成** | `midly` | ゼロコピー高速 SMF パーサ／ライタ。高 PPQN、トラック番号、全 Meta / CC イベントを無劣化保持。 |
| **内蔵軽量ピアノ音源** | `rustysynth` と専用サンプル再生処理 | [同梱 SF2](../assets/README.md) の 30 音 × 3 強度を準備時に一度だけ読み込んで共有する。最大 64 音を 3 次補間で再生し、14 bit ベロシティによる音量・明るさと連続ペダルを反映する。発音処理中のヒープ確保は行わない。 |
| **VST3 ホスト (Mac / Win)** | `vst3` (Coupler COM bindings) + `libloading` | 事前生成済み VST3 C++ COM バインディング。`IComponent` / `IAudioProcessor` / `IEditController` / `IComponentHandler` / `IMidiMapping` / `IPlugView` を実装。 |
| **AudioUnit ホスト (macOS)** | `objc2`, `objc2-audio-toolbox`, `objc2-core-audio-kit`, `objc2-app-kit` | Apple Silicon Mac 上で Ivory II / Ivory 3 双方をネイティブ動作させる AUv2 ホスト、3系統の純正 GUI ローダ、`NSWindow` 透過影制御および App Nap 抑止に使用。 |
| **オフスクリーン GPU & 動画出力 (Phase 2)** | macOS: `objc2-metal`, `objc2-core-video`, `objc2-av-foundation` / Win: `windows` (`Direct3D11`, `DirectWrite`, `MediaFoundation`) + Pure Rust `.mov` Muxer | `wgpu` を追加せず `gpui` と同じ OS ネイティブ GPU & フォント基盤で描画し、`CVMetalTextureCache` / `MFCreateDXGISurfaceBuffer` でハードウェア H.264 エンコーダへ **GPU ゼロコピー供給**する。 |
| **ロックフリー同期** | `rtrb`, `triple_buffer` | オーディオスレッド・MIDIスレッド・`gpui` 描画スレッド間の Wait-Free SPSC リングバッファおよび最新パラメータスナップショット共有。 |
| **WAV 読み書き / 設定 / エラー** | `hound` (＋定期ヘッダ更新ラッパ), `serde` + `toml`, `thiserror` / `anyhow` | クラッシュ耐性付き WAV 出力、TOML 設定管理、ライブラリ層（`thiserror`）とバイナリ層（`anyhow`）のエラー型分離。 |

---

## 4. スレッドモデル・非破壊グラフ更新・リアルタイム安全性

アプリ全体は優先度とリアルタイム制約が異なる **5種類の実行コンテキスト**（＋必要時のみ起動する検疫スキャン子プロセス）で構成される。

```mermaid
flowchart LR
    subgraph MidiThread["1. MIDI Input Callback"]
        MIN["midir Callback\n(Instant::now() Stamp)"]
    end

    subgraph AudioThread["2. Real-Time Audio Thread (FTZ/DAZ, Sub-Block Guard)"]
        CURVE["14-bit Spline Velocity Curve\n(TripleBuffer Consumer)"]
        SCHED["Sample-Accurate Scheduler\n& MIDI State Chase"]
        ARENA["Non-Destructive Slot Arena\n(Ivory Slot 0 -> FX Routing)"]
        CLOCK["Atomic Sample Clock,\nTotal PDC & Peak Meter"]
        CURVE --> SCHED --> ARENA --> CLOCK
    end

    subgraph UiThread["3. Main / GPUI Thread (60-240fps VSync)"]
        DELAYQ["Live Visual Delay Queue\n(Delay = Buffer + PDC + OBS Offset)"]
        GPUI["gpui App & Entities"]
        CTRLW["Control Window"]
        VIEWW["ViewOnly Window\n(Zero-UI OBS Target)"]
        PLUGW["Native Plugin Editor Windows\n(Focus Guard & Mixed DPI)"]
        DELAYQ --> GPUI
        GPUI --> CTRLW
        GPUI --> VIEWW
        GPUI --> PLUGW
    end

    subgraph MidiOutThread["4. External MIDI Out Thread (Optional)"]
        MOUT["spin_sleep Sub-ms Scheduler\n-> midir Output"]
    end

    subgraph IoThread["5. Background I/O & Export Worker"]
        RETRO["Retrospective Buffer (4 MiB)\n& Crash-Safe WAL Journal"]
        WAVW["Checkpointed WAV Writer"]
        GC["Retired Slot Garbage Collector"]
        EXP["Phase 2: Exclusive Graph Owner\n1x MOV(PCM) / MP4(AAC) Exporter"]
    end

    MIN ===|"rtrb (Immediate 0-Delay)"| CURVE
    MIN ===|"rtrb"| RETRO
    MIN ===|"rtrb"| DELAYQ

    GPUI ===|"TripleBuffer"| CURVE
    GPUI ===|"rtrb AudioCommand & ParamEdit"| SCHED
    ARENA ===|"rtrb ParamOut & PCM"| WAVW
    ARENA ===|"rtrb Retired Slots"| GC
    CLOCK ===|"Atomics"| GPUI
    ARENA -.->|"Exclusive Handoff during Phase 2 Export"| EXP
    EXP -.->|"Optional Monitor PCM"| AudioThread
```

### 4.1 ゼロアロケーション MIDI イベントと SMF ノート表現（`msk-core`）
スレッド間キューを流れるライブイベントは `16 bytes` の `Copy` 型とし、SMF 再生・描画用の構造体にはトラック別配色のための `track_index` を明示保持する。

```rust
/// ハードウェア入力および内部スケジューラ用の固定長ライブMIDIイベント（16 bytes, Copy）
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimestampedMidiEvent {
    /// アプリ共通の std::time::Instant 原点からの単調増加マイクロ秒
    pub monotonic_us: u64,
    /// MIDI バイト列（status, data1, data2）
    pub bytes: [u8; 3],
    /// 有効バイト長 (1..=3)
    pub len: u8,
    /// 入力ポート識別子
    pub port_id: u16,
    /// 内部フラグ
    pub flags: u16,
}

/// SMF読み込み後の描画・再生用ノートスパン（トラック別色分け・14-bitベロシティ対応）
#[derive(Debug, Clone, Copy)]
pub struct SmfNoteSpan {
    pub start_us: u64,
    pub end_us: u64,       // 物理 Note Off 時刻（CC64 では延長しない）
    pub track_index: u16,  // SMF トラック番号（右手/左手トラック色分け用）
    pub channel: u8,       // MIDI チャンネル (0..15)
    pub pitch: u8,         // ノート番号 (0..127, 88鍵は 21..=108)
    pub velocity_norm: f32,// CC88統合済み正規化ベロシティ (0.0..=1.0)
}
```

### 4.2 非破壊スロットアリーナによるグラフ更新（Ivory 再ロード防止）
Synthogy Ivory のような数GBの音源を破棄・再ロードしたり、ベロシティカーブ調整で音を途切れさせないため、**パラメータ・スロット実体・ルーティング順序を3層に完全分離**する。

1. **ベロシティカーブ単独更新**: `AudioVelocityCurve`（`f32` 連続三次エルミートスプライン制御点）は `TripleBuffer` 経由でオーディオスレッドへ渡す。カーブ調整中はプラグインに一切触れず即座に次打鍵から反映される。
2. **固定スロットアリーナ（`SlotArena`）**:
   - オーディオスレッドは最大 `MAX_SLOTS = 16`（Slot 0 = Instrument、Slot 1..15 = FX）の固定長配列 `[Option<Box<PluginSlot>>; MAX_SLOTS]` と、各スロット用の事前確保済みステレオ作業バッファ（`MAX_PLUGIN_BLOCK_FRAMES = 512`）を保持する。
   - **新規FX追加時**: UI/Workerスレッドで新FXプラグイン1基のみを `initialize` & `prepare` し、`AudioCommand::InsertSlot { slot_id, node, new_order }` で送り込む。既存の Slot 0（Ivory）はメモリ上も発音状態も無傷のまま維持される。
   - **並び替え・個別バイパス・低遅延ライブバイパス切替時**: 実行順序を表す小さな値型 `RoutingPlan { active_slots: [u8; 16], len: u8, total_pdc_samples: u32 }` のみを `AudioCommand::UpdateRouting(RoutingPlan)` で O(1) 更新する。
   - **スロット削除・音源差し替え時**: 対象 `slot_id` の `Box<PluginSlot>` を `take()` して `garbage_tx` へ送り、Background I/O スレッド上で非同期に `drop` する。

### 4.3 サブブロック分割ガード・`FTZ/DAZ`・`assert_no_alloc`
1. **可変バッファ長のサブブロック分割ガード**:
   - `cpal`（特に Windows WASAPI や一部 CoreAudio デバイス）が事前指定した `MAX_PLUGIN_BLOCK_FRAMES (512)` を超えるフレーム数（例: `1056 frames`）をコールバックに渡してきた場合、`msk-audio` のラッパ層で必ず `512 + 512 + 32` のサブブロックへループ分割する。
   - 各イベントの `sample_offset` も当該サブブロック先頭基準（`0 .. sub_frames`）へスライス変換して `RealtimeAudioProcessor::process` を呼ぶ。これによりプラグインの固定長内部バッファオーバーラン（セグフォールト）を100%防ぐ。
2. **Denormal（非正規化数）スパイク防止**:
   - ピアノ弦の減衰末期やリバーブ残響での極小値計算による CPU 急騰を防ぐため、オーディオコールバック先頭で RAII `ScopedDenormalGuard` を生成し、x86_64 では `MXCSR` の `FTZ` (`Flush-To-Zero`) / `DAZ` (`Denormals-Are-Zero`) ビット、aarch64 (Apple Silicon) では `FPCR.FZ` ビットを確実にセットする。
3. **`assert_no_alloc` テスト強制**:
   - 自社コード区間でのオーディオスレッド内ヒープ確保が `0 byte` であることをグローバルアロケータフックにより CI で自動検証する。

---

## 5. 高精度タイミング制御と「非対称」A/V 完全同期設計

### 5.1 OS ネイティブ遅延取得と単調クロック統合
`cpal` の抽象APIだけではハードウェア固有の出力遅延を取得できないため、`msk-audio` 内にプラットフォーム別の遅延クエリ補助モジュールを設ける：
- **macOS (`CoreAudio`)**: `AudioObjectGetPropertyData` により対象出力デバイスの `kAudioDevicePropertyLatency` + `kAudioDevicePropertySafetyOffset` + ストリームレイテンシの合計サンプル数 $N_{\text{driver\_out}}$ を取得。
- **Windows (`ASIO` / `WASAPI`)**: ASIO 使用時は `ASIOGetLatencies(&in_lat, &out_lat)`、WASAPI 使用時は `IAudioClient::GetStreamLatency` から $N_{\text{driver\_out}}$ を算出。
- **単一クロック基準**: `midir` の OS 固有タイムスタンプ（特に `1ms` 量子化の WinMM）に依存せず、`midir` コールバック突入直後およびオーディオコールバック冒頭で共通の `std::time::Instant`（macOS `mach_absolute_time` / Windows `QueryPerformanceCounter`）を取得し、オーディオコールバック側で 1次 DLL（Delay-Locked Loop）フィルタをかけてジッタを除去した基準時刻アンカーを公開する。

### 5.2 ライブ演奏時の非対称同期（音＝最短即時発音 ／ 映像＝出音追従遅延）
熟達プレイヤーは演奏中に画面を見ずヘッドホンの「出音」だけを聴いており、逆に OBS 配信の視聴者は「出音と映像の一致」を見る。この非対称性に対する最適解として以下のパイプラインを採用する：

1. **音声パス（人工遅延ゼロ）**:
   - `midir` から届いたライブ打鍵は待機バッファを一切挟まず、直後のオーディオコールバック先頭（`sample_offset = 0`）で即座に音源プラグインへ供給する。
   - スピーカー／配信音声バスに音が出るまでの実遅延 $L_{\text{audio\_live}}$ は次式となる：
     $$L_{\text{audio\_live}} = \frac{N_{\text{buffer}} + N_{\text{driver\_out}} + N_{\text{PDC}}}{f_s}$$
   - **高PDC警告と低遅延ライブバイパス**: 後段FXの合計 $N_{\text{PDC}} / f_s > 10\text{ ms}$ となった場合、`gpui` のプラグインラック上に警告バッジ（例: `⚠ +34.2 ms PDC`）を表示。ユーザーが「Live 低遅延モード」を ON にすると、高PDCのFXスロットのみがルーティングから一時バイパスされ $N_{\text{PDC}} \to 0$ となり、即座に数ミリ秒のアコースティックな弾き心地へ復帰する。
2. **映像パス（ロックフリー描画遅延キュー `LiveVisualDelayQueue`）**:
   - ライブMIDIイベントは `msk-scene` 内のリングバッファに一度保持され、GPU描画〜画面提示遅延 $L_{\text{gpu}} \approx 1 / \text{fps}$ とユーザー設定の OBS パイプライン微調整値 $\Delta_{\text{obs}}$（`-100ms` 〜 `+300ms`、デフォルト `0ms`）を加味した以下の発火時刻 $t_{\text{emit}}$ に達したフレームで鍵盤ハイライトおよび上昇バー生成を開始する：
     $$t_{\text{emit}} = t_{\text{midi\_in}} + \max\left(0,\ L_{\text{audio\_live}} - L_{\text{gpu}} + \Delta_{\text{obs}}\right)$$
   - これにより、**演奏者の耳への発音遅延を 1 マイクロ秒も増やすことなく、アプリ出口（およびOBS配信上）での打鍵映像と出音を `±1フレーム以内` で完全一致**させる。

### 5.3 SMF 再生時の A/V 同期と MIDI State Chase
- **SMF 再生同期**: オーディオスレッドが公開する `(generated_timeline_us, callback_anchor_us)` に対し、`gpui` フレーム提示時刻 $t_{\text{present}}$ で描画すべき曲内時刻 $t_{\text{vis}}$ を次式で算出する：
  $$t_{\text{vis}} = t_{\text{generated}} + \text{speed} \times \left( (t_{\text{present}} - t_{\text{callback\_anchor}}) - (L_{\text{audio\_live}} + \Delta_{\text{manual}}) \right)$$
- **シーク / A-B ループ時の MIDI State Chase**:
  - シークやループ折り返し時に `RealtimeAudioProcessor::reset()` を無条件に呼ぶと Ivory の共鳴やリバーブ残響が不自然にブツ切りになるため、通常シークでは `ActiveVoiceBitset`（16ch × 128音）を参照して**現在発音中のノートにのみ `NoteOff` を送出**する（緊急消音用の Panic ボタン押下時のみ `reset()` を実行）。
  - 同時に SMF 読み込み時に事前構築した `CcTimelineIndex` を二分探索し、ジャンプ先ティック時点での最新 `CC64` / `CC66` / `CC67` / `PitchBend` 値を即座に音源およびペダル平滑化フィルタへ再送（Chase）する。

---

## 6. プラグインチェーンホスト設計（VST3 & AudioUnit & 検疫スキャナ）

### 6.1 別プロセス検疫プラグインスキャナ（Out-of-Process Quarantine Scanner）
メインプロセスの起動 `< 0.5秒` と耐クラッシュ性を守るため、プラグインディレクトリの走査は以下の2段階で行う：
1. メインプロセスはバンドルのパスと更新日時（`mtime`）のみを高速チェックし、`{app_data_dir}/plugin_cache.json` にヒットしたプラグインはメタデータ（名前・UID・入出力バス構成・Instrument/FX種別）を即座にロードする（数ミリ秒で完了）。
2. 未キャッシュまたは更新されたプラグインが見つかった場合のみ、バックグラウンドで自身のバイナリを **`midiseokey --scan-plugin <vst3|au> <bundle_path>`** として子プロセス起動し、標準出力 JSON でメタデータを受け取る。
   - 不良プラグインがセグフォールトしても子プロセスが落ちるだけでメインアプリは無傷であり、ブラックリストに記録して次回以降スキップする。
   - Ivory II 等の iLok 未認証ダイアログでブロックした場合はタイムアウト検知し、UI 上で「認証待ち／再スキャン」として非ブロッキング通知する。

### 6.2 `CC88` 高分解能ベロシティの CA-031 ステートマシンと連続カーブ評価
1. **CA-031 準拠 Prefix ステートマシン**:
   - チャンネルごとに `pending_cc88_lsb: Option<u8>` を保持する。`CC88 (val)` 受信で `Some(val & 0x7F)` をセットし、直後に `CC64`（ペダル）等の他 CC が割り込んでも破棄せず保持し続ける。
   - 次の `NoteOn` 到着時、`vel_msb == 0`（Running Status による実質 `NoteOff`）であれば `pending_cc88_lsb` を破棄して `NoteOff` とし、`vel_msb > 0` であれば `raw_14bit = ((vel_msb as u16) << 7) | (lsb.unwrap_or(0) as u16)` を合成して `f32` (`0.0..=1.0`) へ正規化した直後に `pending_cc88_lsb = None` にクリアする。
2. **14-bit 分解能を潰さない連続スプライン変換**:
   - `AudioVelocityCurve` および `VisualVelocityCurve` は 128 段階の粗い LUT ではなく、`f32` 入力に対する単調三次エルミート補間（Monotone Cubic Hermite Spline）で連続評価し、**Ivory 3** 等の VST3 float ベロシティ音源へ 14-bit 以上の滑らかなタッチ分解能をそのまま届ける。

### 6.3 VST3 ホストの双方向パラメータ同期と `ProcessContext`（macOS / Windows）
1. **MIDI CC → `IParameterChanges` 変換とフォールバック**:
   - ロード時に `IEditController::queryInterface::<IMidiMapping>()` で各チャンネルの全 CC (`CC64`/`CC66`/`CC67` 等) と PitchBend の対応 `ParamID` をキャッシュし、オーディオスレッドでは `ProcessData::inputParameterChanges` にサンプルオフセット付きで注入する（`IMidiMapping` 未実装の特殊プラグイン向けに、レガシー `LegacyMIDICCOutEvent` / 汎用 CC パラメータ探索フォールバックも備える）。
2. **純正 GUI 操作の双方向ロックフリー同期（`IComponentHandler` ブリッジ）**:
   - `IComponent` と `IEditController` が分離実装された VST3 プラグイン向けに `IConnectionPoint::connect` を接続する。
   - ユーザーが純正 GUI 上でツマミ（Ivory の蓋開閉やリバーブタイム等）を操作するとメインスレッドで呼ばれる `IComponentHandler::performEdit(param_id, value)` を受け、**`gui_param_tx` (SPSC `rtrb`) 経由でオーディオスレッドへ転送し、次ブロックの `ProcessData::inputParameterChanges`（`sampleOffset = 0`）に合流注入**する。逆方向の `outputParameterChanges`（プラグイン内部オートメーションやメーター）も `param_out_tx` 経由でメインスレッドへ還流させる。
   - `IComponentHandler::restartComponent(flags)` において `kLatencyChanged` が通知された際は、スロットの `latency_samples()` を再取得してチェーン合計 $N_{\text{PDC}}$ をアトミック更新する。
3. **`Vst::ProcessContext` の常時供給**:
   - テンポ同期系・空間系 FX プラグインが null 参照や誤動作を起こさないよう、毎ブロック有効な `ProcessContext`（`sampleRate`, `tempo`, `projectTimeSamples`, `continousTimeSamples`, `state = kPlaying | kTempoValid`）を必ずセットする（AUv2 側も同様に `HostCallbackInfo` を提供する）。

### 6.4 AudioUnit v2 ホストと 3系統 GUI フォールバック（macOS）
- **サンプル精度レンダリング**: `MusicDeviceMIDIEvent(au, status, d1, d2, sample_offset)` でブロック内オフセット指定送信後に `AudioUnitRender` を実行。AU スロット設定で「`CC88` 高分解能 Prefix 送出 ON/OFF（非対応 AU プラグイン誤動作防止用の標準 ON / 個別 OFF トグル）」を提供する。
- **AU 純正 GUI の 3段階解決**:
  1. `AUAudioUnit` ブリッジ経由の `requestViewController`（モダン AUv3 互換ビュー）
  2. `kAudioUnitProperty_CocoaUI` からバンドルをロードし `AUCocoaUIBase` (`uiViewForAudioUnit:withSize:`) で `NSView` を生成するレガシー Cocoa 経路（**Ivory II American Concert D** で必須）
  3. カスタム GUI 非搭載 AU 向けに、パラメータ一覧を `gpui` スライダーとして自動生成する Generic Parameter View フォールバック

### 6.5 プラグイン純正 GUI ウィンドウと `gpui` の共存防護
- **ショートカットキー横取り防止（Focus Guard）**: `NativePluginWindowManager` が開いているいずれかのプラグイン `NSWindow` / `HWND` が OS のフォーカス（`NSApp.keyWindow` / `GetForegroundWindow`）を持っている間は、`gpui` 側のグローバル／アプリキーバインド（`Space` 再生停止等）を無効化し、プラグイン内のプリセット名入力や数値入力を一切妨害しない。
- **Windows Mixed-Mode HiDPI 制御**: `gpui` プロセス自体は `PER_MONITOR_AWARE_V2` で動作させつつ、`IPlugViewContentScaleSupport` を実装していない古い VST3 プラグイン用の `HWND` を生成する瞬間のみ `SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED)` を適用し、高解像度モニタでのプラグインUI極小化やクリック座標ズレを防止する。

---

## 7. `gpui` UI・マルチウィンドウ・OBSキャプチャ詳細設計

### 7.1 UI映り込みゼロのマルチウィンドウ設計と解像度固定
- `ControlWindowView` と分離生成される `ViewOnlyWindowView` は、`gpui` の型レベルで `PianoVisualizerElement`（＋Phase 2 の `ChordHudElement`）以外の UI コンポーネントを一切持たない。
- **解像度プリセット＆位置固定**: フレームレス（`titlebar: None`）の ViewOnly 窓でも OBS のクロップ・レイアウト設定が毎回ズレないよう、コントロール窓側から ViewOnly 窓のクライアント領域サイズ（`1920x1080`、`1920x360`、任意幅×高さ px）とスクリーン座標を数値指定・ロック・次回起動時復元できる。

### 7.2 落下（Falling）・上昇（Rising）の統一座標投影とペダル平滑化（`msk-scene`）
- **座標投影**: 物理押下区間 $[t_{\text{on}}, t_{\text{off}}]$ に基づき、落下モードは未来窓 $[t_{\text{vis}}, t_{\text{vis}} + T_{\text{span}}]$、上昇モードおよび ViewOnly は過去〜現在窓 $[t_{\text{vis}} - T_{\text{span}}, t_{\text{vis}}]$ を $y_{\text{key}}$ 基準で線形投影する（サスティンペダル `CC64` でバー長を引き伸ばさない）。
- **点滅防止ペダル平滑化**: `CC64` 正規化値 $u \in [0, 1]$ に対し、非対称1次指数平滑化フィルタ（踏み込み $\tau_{\text{attack}} = 0.18\text{s}$ ／ 解放 $\tau_{\text{release}} = 0.52\text{s}$）を適用し、高速なレガートペダル踏み替え時の明滅（フリッカー）を完全に抑止する。
  - **ダーク背景時**: Oklch 色空間（$\Delta L \le 0.035$）で背景グラデーションを穏やかに色調シフト。
  - **アルファ透過時**: 上部空間は完全透明 `(0, 0, 0, 0)` のまま、鍵盤背後 $[y_{\text{key}} - 88\text{px}, y_{\text{key}}]$ にのみ下端アルファ `0.26 * s` → 上端 `0.0` のアンビエントグロウ帯を描画。

### 7.3 OS別の OBS キャプチャ挙動と防護策
1. **macOS（ScreenCaptureKit アルファ透過＋裏窓フリーズ防止）**:
   - `gpui` の `WindowBackgroundAppearance::Transparent` に加え、生成された ViewOnly `NSWindow` に対して `objc2-app-kit` 経由で **`ns_window.setHasShadow(false)`** を明示適用する。これにより macOS WindowServer が上昇ノーツの外周に動的な黒ドロップシャドウを焼き込む現象を防止する。
   - **Occlusion / App Nap 停止防止**: 1モニター環境で ViewOnly 窓の上に Ivory の大型 GUI 窓や他アプリが完全に重なった（Occluded）際、macOS が省電力機構で描画コールバックを停止して OBS 映像がフリーズするのを防ぐため、ViewOnly 表示中・再生録音中は `NSProcessInfo` で `NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical` トークンを保持し、`CVDisplayLink` が Occlusion 抑制された場合は高精度タイマー駆動へ自動フォールバックして ViewOnly サーフェスを更新し続ける。
2. **Windows（アルファ透過検証とクロマキー単色フォールバック）**:
   - Windows の OBS 標準「ウィンドウキャプチャ（WGC）」は OS 仕様上アルファ透過を保持せず、`gpui` の DirectComposition スワップチェーンに対する透過取り込みは OBS「ゲームキャプチャ（透明度を許可）」のフック互換性に依存する（Phase 1 初期 PoC で実機検証）。
   - 外部プラグイン（Spout2 等）は導入せず、透過フック非対応環境ではワンクリックで切り替えられる**クロマキー単色背景モード（`#00FF00` / `#0000FF` / 任意色）**で確実に運用する。
   - **クロマキー最適化ブレンド**: 背景が `ChromaKey` モードに設定されている間は、背景色の緑／青成分とノーツ周辺の半透明グロウが混色して OBS クロマキー抜きの際に汚い色フチ（スピル）が残らないよう、外周グロウのアルファブレンディングをクロマキー安全なシャープ減衰／内発光表現へ自動切替する。

---

## 8. 録音・常時遡りバッファ・クラッシュ保護設計

1. **常時遡り MIDI リングバッファ（固定 4 MiB）**:
   - 録音ワーカーはライブ MIDI を `262,144` イベント（16 B × $2^{18}$ = `4 MiB`）の固定リングバッファに保持する。保持時間はイベント密度に依存する。上書き時には押鍵とコントローラーの状態を引き継ぐ。
   - **Save last 2 min** は保存要求時の単調時計を基準に直前 120 秒を切り出す。区間内の無音を保ち、開始時点の押鍵を復元し、末尾で鍵とペダルを離す。容量超過で区間の一部が失われた場合は画面で知らせる。
   - **Save last take** は「全鍵盤離鍵 かつ `CC64 < 10` が `5.0秒` 以上続いた無音ギャップ」から直前テイクを自動区切り検出し、区間先頭のペダル初期値注入と末尾の未離鍵 `NoteOff` 補完を行って破綻のない `960 PPQN` SMF を出力する。
   - 録音ワーカーは遡り保存要求時にのみ履歴をコピーする。書き出し待ちの履歴は 1 件までとする。通常録音は 4,096 イベント単位で領域を追加し、停止時に所有権を移す。専用スレッドが SMF 変換とファイルの同期・公開を順次処理する。保存失敗時には終了後も当該セッションの WAL を残す。
2. **クラッシュセーフ MIDI WAL ジャーナル & WAV 定期チェックポイント**:
   - 録音専用ワーカーが MIDI 入力を `{app_data_dir}/midiseokey/recovery/session_<unix_ms>_<pid>.wal` へ 1 秒間隔で追記・同期する。正常終了時は保存の成功を確認して当該セッションの WAL を削除し、過去の復旧候補は `.mid` の排他的な保存に成功するかユーザーが明示的に破棄するまで保持する。
   - Phase 2 のリアルタイム同時 `.wav` 録音では、万が一録音途中にプラグインがクラッシュしても `0 byte` の壊れた WAV ファイルにならないよう、2秒おきに RIFF `data` チャンクサイズヘッダを更新（4GB超時は RF64 自動遷移）し、次回起動時の実ファイル長からのヘッダ自動修復も備える。

---

## 9. 等速映像エクスポート（MOV / MP4）& WAVバウンス設計 *(Phase 2)*

### 9.1 プラグイングラフの排他所有権移譲とスピーカー試聴モニタ
VST3 / AU インスタンスは非スレッドセーフであり、かつ Ivory を2重ロードするのはメモリ上非現実的であるため、エクスポート時は**単一の `SlotArena` 所有権をステートマシンで一時移譲**する：

1. **エクスポート開始**: `AudioCommand::DetachArenaForExport` によりリアルタイム Audio スレッドから `SlotArena` を切り離し、全スロットの `reset()` を呼んで残響をクリアした上で Export ワーカースレッドへ所有権を渡す（UI はエクスポート進捗モーダル状態へ遷移）。
2. **エクスポート中のスピーカー試聴（Live Audio Monitor）**: 1x 等速で進んでいる間（例: 5分の曲なら5分間）、Export ワーカーが生成した PCM をロックフリー SPSC キュー `export_monitor_tx` へコピー送出し、待機中の `cpal` オーディオスレッドがそれをスピーカーへスルー出力する（UI 上の Mute トグルで無音書き出しにも即切替可）。
3. **完了・キャンセル時**: `SlotArena` を `reset()` してリアルタイム Audio スレッドへ返却し、即座に通常演奏モードへ復帰する。

### 9.2 PDC プリロール破棄・0.5秒ルックアヘッドフェードアウト・1x ロックステップ制御

```mermaid
sequenceDiagram
    participant Pacer as 1x Wall-Clock Pacer
    participant Arena as Detached SlotArena (Ivory + FX)
    participant Fifo as 0.5s Lookahead PCM FIFO
    participant GPU as OS-Native Offscreen GPU<br/>(Metal / D3D11 + CoreText / DirectWrite)
    participant Mux as Hardware Video/Audio Muxer<br/>(MOV+PCM24 / MP4+AAC)

    Note over Pacer,Arena: Step 0: PDC Pre-Roll Discard (音ズレゼロ化)
    Pacer->>Arena: Pump exact N_PDC samples at 1x pace & DISCARD initial latent silence

    loop Frame k = 0, 1, 2, ... (until Visual Clear AND Audio < -70 dBFS)
        Pacer->>Pacer: Throttle until wall_elapsed >= k / fps (1x Disk-Streaming Safe)
        Pacer->>Arena: Process exact N_k = S_{k+1} - S_k samples
        Arena-->>Fifo: Push PCM Chunk (and optional tap to Speaker Monitor)
        Fifo-->>Mux: Flush PCM older than 0.5s to Audio Track
        Pacer->>GPU: Render VisualizerScene(t = k/fps, include_hud = opt) to Shared GPU Texture
        GPU-->>Mux: Zero-Copy Submit Texture (CVPixelBuffer / DXGISurface, BT.709, PTS = k/fps)
    end

    Note over Fifo,Mux: Step Final: Apply 0.5s Cosine Fade-Out in-place to remaining FIFO & Flush
    Fifo-->>Mux: Flush faded-out final 0.5s PCM & Finalize Container (FastStart)
```

1. **PDC プリロール破棄（1フレーム目からの完全 A/V 一致）**:
   - チェーン合計遅延が $N_{\text{PDC}}$ サンプルある場合、プラグインの最初の $N_{\text{PDC}}$ サンプル出力は内部バッファの初期無音である。そのため映像フレーム $k = 0$ (`PTS = 0`) を開始する直前に、まず 1x ペースを維持したまま曲頭イベントを投入して $N_{\text{PDC}}$ サンプル分だけオーディオチェーンを空回しし、その出力 PCM を破棄する。$N_{\text{PDC}} + 1$ サンプル目からを音声 `PTS = 0` として記録することで、高遅延FX使用時も動画先頭から `0 サンプル誤差` で音と映像が一致する（任意の曲頭無音余白 `pre_roll_sec`、例 `0.5秒` の付与にも対応）。
2. **ドリフトゼロのサンプル進行**:
   - フレーム $k$ の累積サンプル境界を $S_k = \lfloor k \cdot f_s / \text{fps} + 0.5 \rfloor$、当フレーム処理サンプル数を $N_k = S_{k+1} - S_k$（内部で `<= 512` サンプルのサブブロックに分割）とし、長時間動画でも累積 A/V ドリフトを厳密に `0` に保つ。
3. **0.5秒 PCM ルックアヘッド FIFO によるストリーミング・フェードアウト**:
   - ストリーミング圧縮エンコーダへ一度送った音声は後から遡ってフェードアウトできないため、Muxer の手前に常時 **`0.5秒` 分（48kHz ステレオ `f32` で約 `192 KB`）の FIFO リングバッファ**を置く。
   - 曲末の終了条件（① 最後のノーツバーが画面上端を通過 かつ ペダル平滑化値 $s_k < 0.005$、および ② 直近 `250ms` ピークが `-70 dBFS` 未満に減衰、または `max_post_roll_sec` 到達）が成立した瞬間、FIFO 内に残っている未送出の末尾 `0.5秒` 分の PCM にインプレースでコサインフェードアウトを適用してから Muxer へフラッシュする。

### 9.3 GPU ゼロコピーオフスクリーン描画・HUDテキスト合成・2プリセット出力
- **単一ビジュアル品質 & Zero-Copy GPU エンコード**:
  - **macOS**: `IOSurface` バックドの `CVPixelBufferPool` から `CVMetalTextureCache` で直接 Metal レンダーターゲットを生成。`gpui` と共通の SDF 角丸矩形＆解析的グロウシェーダ、および `CoreText` による**音名・コード名 HUD（エクスポートオプションで ON/OFF 選択可）**を描画し、CPU Readback ゼロで `AVAssetWriter` (`VideoToolbox` H.264) へ投入する（`isReadyForMoreMediaData` でバックプレッシャー制御）。
  - **Windows**: `ID3D11Texture2D` レンダーターゲット上に D3D11 シェーダ＋`DirectWrite`（HUD ON 時）で描画し、`MFCreateDXGISurfaceBuffer` で GPU メモリのまま Media Foundation ハードウェア H.264 MFT（NVENC / QSV / AMF）へゼロコピー投入する。
  - **カラースペース明示**: QuickTime や YouTube 再エンコード時の黒浮き・ガンマずれを防ぐため、出力ストリームに `BT.709`（Color Primaries / Transfer Characteristics / YCbCr Matrix）メタデータを明示付与する。
- **2つの出力フォーマットプリセット実装仕様**:
  1. **YouTube・高音質マスター用（`MOV`: H.264 + Linear PCM 24-bit）**:
     - **macOS**: `AVAssetWriter` (`AVFileTypeQuickTimeMovie`) + H.264 High Profile + `kAudioFormatLinearPCM` (24-bit little-endian integer PCM)。
     - **Windows**: Windows 標準の `IMFSinkWriter` QuickTime シンクは非圧縮 PCM 出力ストリームを `MF_E_INVALIDMEDIATYPE` で拒否する制約があるため、映像のみ Media Foundation ハードウェア H.264 MFT (`IMFTransform`) で NAL ビットストリームへ高速ハードウェアエンコードし、コンテナ多重化は Pure Rust 製の軽量 QuickTime `.mov` ライタ（`avc1` 映像トラック ＋ `in24` 24-bit Linear PCM 音声トラック、`moov` 先頭 FastStart 配置）で直接書き出す。これにより外部 FFmpeg 不要で両 OS 完全互換の高音質 `.mov` を出力する。
  2. **X (Twitter)・SNS汎用（`MP4`: H.264 + AAC-LC）**:
     - **macOS**: `AVAssetWriter` (`AVFileTypeMPEG4`, `shouldOptimizeForNetworkUse = true` による FastStart) + H.264 + AAC-LC (`320 kbps`)。
     - **Windows**: `IMFSinkWriter` (`.mp4`) + H.264 + Media Foundation 標準 AAC MFT（Windows 標準 MFT 仕様上限であるステレオ **`192 kbps`** `MF_MT_AUDIO_AVG_BYTES_PER_SECOND = 24000` を設定して初期化エラーを回避）。

---

## 10. 設定データ・プリセット管理スキーマ

設定およびセッションプロファイルは `{app_config_dir}/midiseokey/` 配下に TOML 形式で保存する。

```toml
# config.toml の構成イメージ (v1.1)
[audio]
driver = "CoreAudio"               # "CoreAudio" | "ASIO" | "WASAPI"
device_name = "Universal Audio Thunderbolt"
sample_rate = 48000
buffer_size = 128
pdc_warning_threshold_ms = 10.0
live_bypass_high_pdc_fx = false
playback_av_offset_ms = 0.0        # SMF再生時の微調整 (-200..+300)
live_obs_visual_offset_ms = 0.0    # ライブ配信時の映像追加オフセット (-100..+300)

[midi]
active_input_port = "Kawai VPC1"
retrospective_minutes = 30

[curves]
link_visual_to_audio = false
audio_control_points = [[0.0, 0.0], [0.45, 0.52], [1.0, 1.0]]
visual_control_points = [[0.0, 0.08], [0.5, 0.58], [1.0, 1.0]]

[visual]
flow_mode = "Rising"               # "Rising" | "Falling"
time_span_sec = 2.4
coloring_mode = "Velocity"         # "Velocity" | "Track"
theme = "ObsidianGold"
background_mode = "Transparent"    # "Dark" | "Transparent" | "ChromaKey"
chroma_key_hex = "#00FF00"
fps_cap = 0                        # 0 = Native VSync (120/240Hz), 60 = Stream Cap
show_chord_hud = false             # Phase 2: ライブ/再生時の音名・コード名HUD

[view_only_window]
preset_size = [1920, 1080]         # OBSレイアウト維持用の固定ピクセルサイズ
remember_position = true
last_origin = [100, 100]

[export]                           # Phase 2: 等速映像エクスポート設定
format_preset = "YouTubeMovPcm24"  # "YouTubeMovPcm24" | "SnsMp4Aac"
resolution = [1920, 1080]          # [1920, 1080] | [3840, 2160]
fps = 60
include_chord_hud = false          # 書き出し映像への音名・コード名HUD描画ON/OFF
pre_roll_sec = 0.5
max_post_roll_sec = 15.0
monitor_audio_during_export = true

[[plugin_chain.slots]]
role = "Instrument"
format = "AU"                      # "VST3" | "AU"
identifier = "aumu:Ivry:SynG"      # Ivory American Concert D
state_file = "states/slot_0_ivory.bin"
send_au_cc88 = true
bypassed = false

[[plugin_chain.slots]]
role = "Effect"
format = "VST3"
identifier = "56535456565676616C68616C6C617676"
state_file = "states/slot_1_reverb.vstpreset"
bypassed = false
```

---

## 11. 検証・テスト・初期 PoC 戦略

1. **Phase 1 最優先実機 PoC（ウィンドウ透過・裏窓描画・プラグインGUI同居）**:
   - **macOS**: `gpui` ViewOnly 透過窓（`hasShadow = false`）の上に Ivory 純正 GUI を完全に重ねた Occluded 状態で、ScreenCaptureKit 経由の OBS 映像が 60/120fps で一切フリーズせず黒フチも出ないことを検証する。
   - **Windows**: `gpui` DirectComposition 窓に対する OBS ゲームキャプチャ透過可否を実機確認するとともに、クロマキー単色フォールバック時のスピル抑制グロウが OBS クロマキーフィルタで色残りなく抜けることを検証する。
2. **リアルタイムオーディオスレッド安全性・耐クラッシュテスト**:
   - `assert_no_alloc` 有効下での再生・打鍵・非破壊FXルーティング更新・MIDI State Chase テストに加え、`cpal` からの変則バッファサイズ（例: `17`, `513`, `2048` frames）注入に対するサブブロック分割境界テスト、`--scan-plugin` への意図的クラッシュダミープラグイン投入テストを CI で自動実行する。
3. **VST3 双方向同期 & Ivory 実機互換テスト**:
   - VST3 純正 GUI ツマミ操作（`IComponentHandler::performEdit` → SPSC → `inputParameterChanges`）によるリアルタイム音色変化、動的 `kLatencyChanged` 追従、CA-031 `CC88` + `CC64` 同時踏み込みステートマシン、および Ivory (AU / VST3) ステート保存復元の往復検証を実施する。
4. **A/V 同期 & エクスポート先頭アライン検証**:
   - `4096 samples` のダミー PDC を持つテスト用 FX を挿入した状態で、①ライブ演奏時の映像遅延キュー同期誤差 `< 1 フレーム`、および ②Phase 2 エクスポート動画（`MOV+PCM` / `MP4+AAC`）の `PTS = 0` インパルス波形と鍵盤ヒットフレームが **サンプル単位で一致（PDCプリロール破棄が正常機能）**し、末尾 `0.5秒` コサインフェードアウトでクリックノイズがゼロであることを自動テストで検証する。

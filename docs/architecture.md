# midiseokey アーキテクチャ・詳細設計書

v1.2 · 2026-12-21 · Rust 2024 / gpui · macOS / Windows

[PRDと5つのユースケース](prd.md) · [今後の実装項目と完了条件](implementation.md) · [検証記録](wave4-validation.md)

## 1. 設計原則と現状

**演奏を最優先する。** デフォルトは内蔵Grand Pianoを使う1 Part構成。音源の追加、別経路での配信、WAV収録は必要なときだけ有効にする。以下は移行先の設計も含む。[実装一覧](implementation.md)で完了条件と検証範囲を管理する。

| 境界 | 現在 | 移行先 |
|---|---|---|
| 入力と録音 | 複数の独立した鍵盤・外部ペダルとPC鍵盤、Part別のFormat 0/1保存とWAL復旧、MasterのWAV録音 | 音源を共有するPartの個別WAV |
| 音声 | 共通の`SlotArena`とPart別の内蔵・VST3・AU音源を併用し、それぞれにVST3エフェクトを直列に追加可能。Monitorでは実際の音源か内蔵ピアノを選択可能。Masterで各経路の遅延をそろえ、別デバイスへ送出 | Master全体のFX |
| 表示 | 共通の演奏履歴をControlはMonitor、ViewOnlyはMasterの時刻で投影。Part別の色・記号。動画は固定時刻で描画（macOS） | Windowsの動画描画 |
| ファイル | SMF読込・録音、直近2分保存、WAL復旧、MasterのWAV同時録音、曲ごとの音源・エフェクト設定の保存、MIDIからのWAV書き出し、音声付きMOV・MP4（macOS） | Windowsの動画出力 |

### 1.1 処理を分ける原則

1. **Real-Time Audio Safety（オーディオスレッドの完全ロックフリー・ゼロアロケーション・異常値防護）**
   - ホストの音声コールバックでは、ヒープの確保・解放、ロック待ち、ファイルI/Oを避ける。事前確保した領域の上限を超えた場合は再確保せず、経路ごとに欠落を通知する。
   - コールバック冒頭で必ず非正規化浮動小数点数（Denormal）をゼロフラッシュする CPU フラグ（`FTZ / DAZ`）を有効化し、`cpal` の可変バッファ長は事前宣言した固定上限 `MAX_PLUGIN_BLOCK_FRAMES` 以下のサブブロックへ厳密分割して C++ プラグインのバッファ破壊と CPU スパイクを防止する。
2. **出力先ごとの時刻**
   - MIDIの入力時刻は共通の単調時計で記録する。ライブのMonitorは次の処理可能なブロックから発音し、Master、録音、描画の完了を待たない。
   - ControlとFocusはMonitorに、ViewOnlyはMasterに同期する。書き出し時はファイルのサンプル位置から描画時刻を算出する。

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

現行の依存は[Cargo.toml](../Cargo.toml)とCargo.lockを参照。動画の[フレーム描画とファイル出力](#sec-9)は画面と描画コードを共有するため、`msk-ui`に置く。`msk-export`は追加候補として図に残す。

```text
midiseokey/
├── Cargo.toml                  # Workspace 定義・gpui rev固定・共通 lints 設定
├── assets/
│   └── default_piano.sf2       # 初期同梱の軽量ピアノ SoundFont
├── docs/
│   ├── prd.md                  # プロダクト要件定義書
│   ├── implementation.md       # 未完了機能と受け入れ条件
│   └── architecture.md         # 本設計書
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
    AUDIO --> MIDI
    UI --> CORE
    AUDIO --> PLUGIN
    AUDIO --> CORE["msk-core"]
    MIDI --> CORE
    PLUGIN --> CORE
    SCENE --> CORE
```

---

## 3. 技術スタック・主要クレート選定

表には将来の選定候補も含む。特にWindowsのドライバ、動画出力は検証または実装が残っている。

| 領域 | 採用クレート / OS API | 選定理由・役割 |
| :--- | :--- | :--- |
| **UI / マルチウィンドウ / ライブ描画** | `gpui` 0.3 | Metal (macOS) / Direct3D 11 + DirectWrite (Windows) ネイティブ駆動、`cx.open_window` マルチウィンドウ、`WindowBackgroundAppearance::Transparent` 透過窓、`canvas` + `paint_quad` / `paint_shadows` による角丸バー＆解析的グロウ高速バッチ描画。 |
| **オーディオ I/O & 遅延取得** | `cpal`（ASIOは追加候補） + OS ネイティブ補助 API | `cpal` でストリーム駆動しつつ、`cpal` 単体では取れないハードウェア遅延（macOS `CoreAudio` `DeviceLatency`/`SafetyOffset`、Windows `ASIOGetLatencies` / `IAudioClient::GetStreamLatency`）をネイティブ FFI で直接取得して自動 A/V 同期精度を担保。 |
| **MIDI ハードウェア I/O** | `midir` | CoreMIDI (macOS) / WinMM (Windows) 対応。WinMM の `1ms` タイムスタンプ粒度・エポック差異を避けるため、コールバック突入直後に共通の `std::time::Instant` 単調クロックを刻印する。 |
| **SMF (`.mid`) 解析・生成** | `midly` | ゼロコピー高速 SMF パーサ／ライタ。高 PPQN、トラック番号、全 Meta / CC イベントを無劣化保持。 |
| **内蔵軽量ピアノ音源** | `rustysynth` と専用サンプル再生処理 | [同梱 SF2](../assets/README.md) の 30 音 × 3 強度を準備時に一度だけ読み込んで共有する。最大 64 音を 3 次補間で再生し、14 bit ベロシティによる音量・明るさと連続ペダルを反映する。発音処理中のヒープ確保は行わない。 |
| **VST3 ホスト (Mac / Win)** | `vst3` (Coupler COM bindings) + `libloading` | 事前生成済み VST3 C++ COM バインディング。`IComponent` / `IAudioProcessor` / `IEditController` / `IComponentHandler` / `IMidiMapping` / `IPlugView` を実装。 |
| **AudioUnit ホスト (macOS)** | `objc2`, `objc2-audio-toolbox`, `objc2-core-audio-kit`, `objc2-app-kit` | Apple Silicon Mac 上で Ivory II / Ivory 3 双方をネイティブ動作させる AUv2 ホスト、3系統の純正 GUI ローダ、`NSWindow` 透過影制御および App Nap 抑止に使用。 |
| **オフスクリーン GPU & 動画出力 (Phase 2)** | macOS: `objc2-metal`, `objc2-core-video`, `objc2-av-foundation` / Win: `windows` (`Direct3D11`, `DirectWrite`, `MediaFoundation`) + Pure Rust `.mov` Muxer | `wgpu` を追加せず `gpui` と同じ OS ネイティブ GPU & フォント基盤で描画し、`CVMetalTextureCache` / `MFCreateDXGISurfaceBuffer` でハードウェア H.264 エンコーダへ **GPU ゼロコピー供給**する。 |
| **ロックフリー同期** | `rtrb`, `triple_buffer` | オーディオスレッド・MIDIスレッド・`gpui` 描画スレッド間の Wait-Free SPSC リングバッファおよび最新パラメータスナップショット共有。 |
| **WAV 読み書き / 設定 / エラー** | WAVは自前の書き込み処理、`serde` + `serde_json`, `thiserror` / `anyhow` | クラッシュ耐性付き WAV 出力、設定の永続化、ライブラリ層（`thiserror`）とバイナリ層（`anyhow`）のエラー型分離。 |

---

<a id="sec-4"></a>

## 4. スレッドモデル・非破壊グラフ更新・リアルタイム安全性

### 現行のMonitorとMaster（OUT-01）

[Sound画面](../crates/msk-ui/src/control_view/sound.rs)では外部音源またはPart別の音源があるときに切り替える。既定では全Partで音源を共有する。ライブ入力とSMFは同じ[スケジューラ](../crates/msk-audio/src/engine.rs)で音量カーブ・CC88・サンプル位置を確定する。

- **Direct**　選択中の音源とFX、Part別の音源を1回だけ処理し、その出力を奏者が聴く。内部Masterの読み手がいる場合だけ処理済みPCMを複製する。
- **Low latency**　準備済みの内蔵ピアノと、選択中の音源・FXをブロック境界で交換する。[Masterワーカー](../crates/msk-audio/src/monitor.rs)が後者を所有し、音声コールバックは内蔵ピアノだけを鳴らす。Monitor音量とMasterリバーブを別々に制御する。手元の遅延推定にはMasterの申告遅延を加えない。
- **受け渡し**　各サブブロックの演奏イベント、サンプル位置、テンポと拍子を事前確保した有界キューで渡す。投入できなければMasterだけ欠落を数え、古い世代を破棄し、次の有効ブロックで音源をリセットする。緊急消音による破棄は過負荷に数えない。MasterのPCMには先頭フレーム番号を付ける。
- **切り替え**　Directに戻すときはワーカーが音をリセットして同じラックを返す。受け渡し中もMonitorは処理を続ける。押鍵中の音は切り替え先に引き継がない。共通音源とサンプルレートの変更はDirectで行う。Part別の音源は両方で変更できる。
### OBS向けの独立出力（OUT-02）

[Audio routing](../crates/msk-ui/src/control_view/audio_panel/routing.rs)からmacOSとWindowsでCPALの別出力を選択する。配信先は起動時にオフ。OSに登録された仮想ケーブルやループバック機能付き機器を使い、OBS側では対応する入力を取り込む。アプリは仮想ドライバーを導入しない。

- **出力の選択**　Monitorとは名前が異なり、同じサンプルレートで開ける機器を選ぶ。名前の重複や機器の消失はエラーとし、既定デバイスへの自動転送は行わない。新しい出力が無音で起動したことを確認してから送信先を交換する。サンプルレート変更時は先にMaster出力を止める。
- **音声の分離**　[出力処理](../crates/msk-audio/src/broadcast.rs)はFX後のPCMを分岐し、各出力の最終段で音量、ミュート、250 msの試聴音を適用する。左右のメーターはこの処理後の値を表示する。Masterは先頭2チャンネルに出し、モノ機器では左右を平均する。Monitor用の音量と試聴音はMasterや録音用PCMに入らない。
- **機器間の受け渡し**　Masterを有効にしたときだけ32,768フレームの有界キューを確保する。別々のコールバック長に合わせて先読みし、不足時は無音にして再充填する。キューの過剰な滞留や不足は画面に表示する。演奏側は配信側の機器を待たない。
### 配信経路の障害と再開（OUT-03）

- **過負荷**　Masterワーカーへの投入失敗や配信PCMキューのあふれで世代を更新する。音源の処理開始前に記録した世代と送信先の世代を照合し、復帰や機器交換の後に古い音を流さない。キュー不足時は不足分を無音にして、必要な量がそろってから自動復帰する。欠落分にMonitorの音を流用しない。
- **切断**　ドライバーエラー、または2秒を超えるコールバック停止でMasterを無音にして送出を止める。停止後にコールバックだけが戻っても配信を自動再開しない。[設定画面](../crates/msk-ui/src/control_view/audio_panel/routing.rs)とBroadcastタブに状態を表示する。一時的な過負荷の警告は新たな欠落を検出しなければ3秒後に消える。
- **再接続**　[専用スレッド](../crates/msk-audio/src/broadcast/connection.rs)が機器の列挙、オープン、無音起動の確認と終了処理を担当する。Retry Masterでは同じ名前の機器を指定し、接続確定時にMonitorとの重複とサンプルレートを再確認する。接続要求の期限は5秒。失敗やキャンセル時は既存の経路を維持する。成功時は最新の音量とミュートを引き継ぎ、新しいキューに切り替える。
- **保証範囲**　Master機器の障害はMonitorとMIDI録音から分離する。音源自体の処理遅れから手元の発音を保護するにはLow latencyを選ぶ。Directでは奏者とMasterが同じ音源の処理を共有する。同一プロセスのプラグインのクラッシュ、機器間の時計差は[別の処理](#sec-5-1-clock)で補正する。Masterの切断中、ViewOnlyの表示時刻はMonitorを基準にする。

<a id="sec-4-parts"></a>

### Partごとの音源と遅延補正（OUT-04・FX-01）

- **割り当て**　[Parts画面](../crates/msk-ui/src/control_view/mixer.rs)で、複数のライブPartがあるときに音源を選ぶ。選択はPart IDで保持し、[音の設定ファイル](#sec-10-sound)に保存できる。Partごとに独立した `SlotArena` を制御スレッドで準備し、完成したものだけをコマンドキューで渡す。共通の音源とFXには残りのPart、PC鍵盤、SMFだけを渡す。外した音源の破棄も音声コールバックの外で行う。
- **再ロードの回避**　[Part別の音源](../crates/msk-audio/src/monitor/parts.rs)は共通ラックと一緒に1つのまとまりとして移動する。DirectとLow latencyの切り替え、Partの並べ替え、別Partの変更では同じ実体を使い続ける。割り当て時は、共通音源で押したままの鍵とペダルを解放する。
- **Direct**　音声コールバックが全音源を順に処理する。奏者には各音源の出力を補正なしで加算して返し、Masterと録音だけ最も遅い経路にそろえる。手元の表示は最も速い経路に合わせる。音源を別スレッドに分けると完了待ちが必要になるため、並列化しない。
- **Low latency**　[Masterワーカー](../crates/msk-audio/src/monitor.rs)が全音源を所有する。Part別の音源は最大4本の[補助スレッド](../crates/msk-audio/src/monitor/crew.rs)で同時に処理し、完了を待って固定の順で加算する。奏者の内蔵ピアノはこの処理を待たない。
- **過負荷**　コールバックの処理時間がバッファ長を超えた回数を1秒ごとに調べ、3回以上なら手元の音切れとして画面に表示する。Directではその対処としてLow latencyを案内する。自動では切り替えない。
- **補正**　各経路の有効な音源・FXの申告遅延を合計し、最大値との差だけFX後のステレオPCMを遅らせて加算する。先頭フレーム番号とイベントのサンプル位置は共通。無打鍵の区間も処理を続ける。遅延の変更やバイパス時は差を再計算し、長さの変わる補正バッファの内容を破棄する。切替時に一時的な音切れがあり得る。緊急消音と過負荷による世代交代では全経路をリセットする。
- **上限**　複数経路のときだけ経路ごとに131,072フレーム（1 MiB）の補正領域を事前確保する。遅延差が上限を超えるとMasterを消音し、画面に警告を出す。差が範囲内に戻ると再開する。機器間の時計差や映像の同期はSYNCで扱う。

<a id="sec-4-effects"></a>

### エフェクトの列（FX-02）

[Effects画面](../crates/msk-ui/src/control_view/effects.rs)は、共通ラックと、専用音源を持つPartのラックを同じ操作で変更する。[制御側](../crates/msk-ui/src/controller/effects.rs)が列の順番を持ち、変更のたびに全体の順番を `RoutingPlan` で渡す。

- **スロット**　0は音源、1は内蔵リバーブ、2は遅延の検証用、3〜15はVST3エフェクト。新しいエフェクトは、末尾にあるリバーブの直前に入る。Partの音源を替えるときはスロット0だけを差し替え、エフェクトを残す。
- **変更の受け渡し**　[`RackEdit`](../crates/msk-audio/src/command.rs)で追加、削除、並べ替え、バイパスを表す。準備は制御スレッド、反映はブロック境界、破棄は回収キューの先で行う。Low latencyではMasterワーカーに渡す。
- **入り切り**　遅延0のエフェクトは256フレームで原音と混ぜながら切り替え、クリック音を防ぐ。遅延があるものは原音と混ぜると音が濁るため、すぐに切り替える。
- **遅延**　Pro-Q 4は、処理モードで遅延が変わっても `restartComponent` で通知しない。このため1秒ごとに全エフェクトの `getLatencySamples()` を読み直し、変化を補正に反映する。
- **WAV録音中**　追加、削除、並べ替えと、遅延があるエフェクトのバイパスを拒否する。途中で遅延が変わると、残りの音の位置がずれるため。
- **制約**　メインの入出力がステレオのVST3だけを読み込む。処理に失敗したブロックは原音を通す。サイドチェーン入力には無音を渡す。サンプルレートを変えるときは全プラグインの設定を写し取り、新しいレートで開き直す。

### 出力を分ける場合の処理経路（計画）

```mermaid
flowchart LR
    A["USB鍵盤A・Ch.1"] --> MIDI["入力ごとに独立したコールバック"]
    B["USB鍵盤B・Ch.1"] --> MIDI
    MIDI -->|入力別キュー| MON["Monitor処理・内蔵音源"]
    MIDI -->|入力別キュー| LIVE["録音ワーカー・履歴・WAL"]
    MIDI -->|入力別キュー| MASTER["Master処理・Partごとの音源とFX"]
    MIDI -->|入力別キュー| NOTES["演奏履歴・Part別の状態"]
    SMF["SMFと再生指示"] --> MON
    SMF --> MASTER
    SMF --> NOTES
    MON --> HEAD["奏者の出力"]
    MON -.->|時刻| LOCAL["Control・Focus"]
    MASTER --> MIX["遅延を合わせてミックス"]
    MASTER -->|FX後の各Part| WAV["WAV書き込みワーカー"]
    MIX -->|全体| WAV
    MIX --> OUT["OBS用音声出力"]
    OUT -.->|時刻| VIEW["ViewOnly"]
    NOTES --> LOCAL
    NOTES --> VIEW
    LIVE --> SAVE["SMF書き出しワーカー"]
```

- **通常時**は選んだ音源とFXを1回だけ処理し、その出音を直接聴く。配信・録音も同じ音なら生成済みPCMを分岐する。ViewOnly、別音源、WAVの各処理は使用時のみ起動する。
- **分離時**は軽量な内蔵音源のMonitorと、配信・録音用のMasterを別の実行単位で処理する。出力機器が同じでも、MonitorのコールバックでMaster用VST3を実行したり、Masterの準備を待ったりしない。Master側で処理が遅れたらその出力の欠落を記録し、奏者の音とMIDI記録を継続する。プラグイン実行は同一プロセスのため、プロセス全体のクラッシュからの隔離は別課題。
- **キューの所有権**。入力ポートごと、消費先ごとに単一生産者・単一消費者の有界キューを用意する。PC鍵盤は別の生産者とする。複数コールバックで同じSPSCへ書かない。各消費先が同じ版のルーティングを参照する。保存、ログ出力、プラグイン破棄、再接続は音声コールバック外で行う。
- **設定変更**。UI側で必要な音源とバッファを準備し、切替時刻と設定の世代を発行する。ブロック境界で反映し、古い経路で保持した発音は旧経路で解放する。初期化に失敗した場合は現行の設定を残す。

<a id="sec-4-1"></a>

### 4.1 MIDIイベント、複数機器の接続とPart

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

#### 複数の独立したキーボードを同時接続する（UC-5）

[機器接続処理](../crates/msk-ui/src/controller/inputs.rs)でOSのエンドポイントIDごとに接続を開く。初回は先頭の鍵盤を自動選択し、`MIDI input → Set up inputs…` で追加・変更する。1ポートにつき1コールバックを保持し、[割り当て表](../crates/msk-core/src/routing.rs)を適用してから音声、録音、表示へ分配する。

| 層 | 実装 |
|---|---|
| 設定 | 接続中と編集中の設定を分離。Applyで必要な新規ポートを先に開き、経路が変わらない機器は再利用する。変更した経路では押鍵・ペダルを解放しキューを作り直す。通常録音中は設定変更を保留する |
| 入力 | 最大16入力、16 Part。受信チャンネルと両端を含む鍵域で選別する。CC88は機器・チャンネル別に次の打鍵または離鍵まで保持し、対応ノートと一緒に送る。CC64・66・67は指定の送り先にまとめて送る。画面では各Partにつきペダル入力を1つ選択できる |
| 音声 | 単独のPartで別体ペダルがなければ元のチャンネルを保持。それ以外はPart番号を内部チャンネル1〜16に対応させる。入力別キューのブロック開始時点のイベントを時刻順に統合する。内蔵ピアノの押鍵とペダルはチャンネルごとに独立。同一の外部プラグインを共有するPartの分離は音源側のチャンネル処理に依存する |
| 録音・描画 | 録音ワーカーは操作ごとに全入力の受信境界を確定し、時刻順に統合。表示は別のキューから読み、消費が停止しても音声と録音を待たせない。通常録音と遡り保存は割り当て後のチャンネルとPart IDから[名前付きトラックを作る](#sec-8-1) |

システム上で別々に開ける入力ポートを識別の起点にする。機器側で既に1つのポートとチャンネルに混合され、送信元情報がないイベントは分離できない。独立したポートを有効にする手順を案内する。

接続状態はポートごとに管理する。追加時にいずれかの初期化が失敗したら、新しい接続の資源だけを解放する。切断・経路変更時は[入力別の状態](../crates/msk-midi/src/hardware.rs)を使い、その入力が保持している鍵とCC64・66・67を解放し、ピッチベンドを中央に戻す。録音にも解放を記録する。再接続時は各経路のキューを作り直し、古いコールバックのイベントや未消費のCC88が新しい演奏に混ざるのを防ぐ。機器名だけで同型機を結び直さない。

#### 入力キューがあふれたときの復旧

音声・録音・描画はそれぞれ受け取ったイベントを基に状態を管理する。ある経路で失われた操作は推測で復元せず、その経路だけで復旧する。

- [音声](../crates/msk-audio/src/engine.rs)では該当接続の受信を一時的に止め、次の音声ブロックで滞留分を捨て、その入力を解放して受信を再開する。全入力を統合する[共通バッファ](../crates/msk-audio/src/slicer.rs)が埋まり、半数以上を外部入力が占める場合は、最もイベントが多い外部入力チャンネルの処理を解放イベントに置き換える。音声スレッドでメモリの確保・解放を行わない。
- [録音](../crates/msk-midi/src/recording.rs)では入力ごとにキューの末尾1枠を欠落時刻の記録用に確保する。該当入力をその時刻で解放し、通常録音・直近2分・WALへ同じ順序で反映する。入力番号と欠落件数を通知する。保存するMIDIイベントは従来どおり16バイト。
- [描画](../crates/msk-scene/src/delay_queue.rs)ではポートごとに押鍵、CC88、サステインの深さを入力時刻のまま保持する。受信時の欠落ではそのポートの押鍵とペダルを終了し、他のポートの履歴を残す。表示の遅延は[各画面の読取位置](../crates/msk-ui/src/controller/timeline.rs)で加えるため、表示待ちのキューは使わない。

#### 演奏中のPart操作

`Parts` の操作は録音中も受け付け、機器を再接続しない。`Set up inputs…` の追加・分割・削除・名称変更は下書きにまとめ、録音停止後に適用する。レイヤー追加と分割では元のPartへのペダル入力を引き継ぎ、新しいIDを発行する。

- **音声**　[割り当て表](../crates/msk-core/src/routing.rs)から16チャンネル分の左右ゲインを作り、`TripleBuffer` でブロックごとに渡す。内蔵ピアノはハードウェア入力の発音だけに適用し、発音中の変更を64サンプルで滑らかにする。ミュートがソロに優先する。共通リバーブの残響は自然に減衰する。内蔵ピアノでは同じチャンネルでも外部入力とPC鍵盤・SMFの間で押鍵、ペダル、ピッチベンド、全消音を分離する。PC鍵盤とSMFの間では引き続きチャンネルを共有する。Part別の音源は種類によらずFX後に同じゲインを適用する。Directではその結果をMasterにも使い、Low latencyのMasterには適用しない。共通の外部音源を使うPartはDirectで個別に調整できない。
- **表示**　Control・ViewOnlyで同じチャンネル選択を投影時に適用する。非表示中も履歴を更新し、再表示時に押鍵と離鍵を復元する。PC鍵盤は表示対象に残す。
- **MIDI録音**　[録音ワーカー](../crates/msk-midi/src/recording.rs)が受信境界で対象を切り替える。対象から外したPartの押鍵とペダルを記録上で解放し、通常録音・直近保存・WALに反映する。録音対象の変更は過去の履歴を削除しない。

#### Partと入力元の識別

[Partのデータモデル](../crates/msk-core/src/part.rs)と、接続成功時に機器ごとの既定Partを作る処理を実装済み。接続時は一覧の表示位置が変わっても、選択したOSのエンドポイントIDを照合する。[起動時の復元](../crates/msk-ui/src/controller/input_session.rs)では、設定ファイルがないときだけ識別可能な先頭の機器を選ぶ。全機器をOffで保存した場合は入力を開かない。保存済みの機器が不在でもPartを残し、他の機器を元の出力チャンネルで開く。Part別の音源はPart IDで保持し、並べ替えや再割り当てに追従する。

設定済みのPartがある間は、機器がすべて外れていてもバックグラウンドで約1秒ごとに一覧を取得する。macOSでは列挙用のCoreMIDIクライアントを再利用する。IDが再び一意に見つかると自動接続する。`Offline devices` で別機器へ移す場合は、未割り当ての入力を指定し、[対象機器の参照だけを更新](../crates/msk-ui/src/control_view/reassign.rs)する。Part ID、名前、分割、レイヤー、ペダルの送信先を保持する。

| データ | 保持する内容 | 利用先 |
|---|---|---|
| 入力元 | 実行時のポートIDと接続世代、または読み込んだ曲とトラック番号 | 同じCh.1を送る2台、再接続、ライブとSMFを区別 |
| Part | 永続的なPart ID、名前、入力元・チャンネル・鍵域の条件、ペダルの送信先 | ライブ入力とファイル再生の共通ルール |
| 音声設定 | 音源・FX列、ゲイン、パン、ミュート、ソロ、MonitorとMasterへの送り | Partごとの信号処理 |
| 記録・表示設定 | MIDI録音対象、個別WAV対象、表示可否、色、記号、減衰表現 | SMF、WAV、両画面、動画 |

- `port_id`は実行中の識別子。設定保存にはOSの機器識別子と表示名を使い、接続順の変更に耐える。対応先が曖昧なら再選択を求める。生の16バイトイベントは維持し、接続世代と割り当てはキューの送信元とルーティング表で扱う。
- 既定では有効なキーボードごとに1 Partを作る。入力ポートを追加しても既存Partを置き換えない。[再生Part](../crates/msk-midi/src/playback_parts.rs)はFormat 1の演奏トラック、Format 0の発音チャンネルから作る。手動での分割と統合は今後の対応。テンポ専用トラックは発音しない。共通チャンネルの制御を複数トラックで使う既存曲は元の送り先を保持する。
- CC88の待機状態は入力元とチャンネル別に管理する。押鍵はさらに音高と発音先を記録し、同音再打鍵も数える。離鍵は押鍵時の送り先へ送る。ペダルは指定されたPartにのみ適用し、抜線時は該当入力の保持分だけを解放する。同じ音源でチャンネルやペダルが干渉する場合は送り先を分ける。
- 保存時は共通時計で時刻順に統合し、同時刻はポート内の受信順を保つ。ポートごとに録音開始・停止・遡り保存の境界を確定する。過去の演奏に新しいPart設定を遡及適用しないよう、録音と復旧用に割り当ての履歴を残す。

<a id="sec-4-2"></a>

### 4.2 Partごとの音源とFX

現行の`SlotArena`が管理するのは音源1つとその後段FX。複数Partで独立した音を出すときは各Partにこの処理単位を割り当て、並列の出音をMasterで合成する。1つのプラグインインスタンスを複数のスレッドで同時に駆動しない。

1. **ベロシティカーブ単独更新**: `AudioVelocityCurve`（`f32` 連続三次エルミートスプライン制御点）は `TripleBuffer` 経由でオーディオスレッドへ渡す。カーブ調整中はプラグインに一切触れず即座に次打鍵から反映される。
2. **固定スロットアリーナ（`SlotArena`）**:
   - オーディオスレッドは最大 `MAX_SLOTS = 16`（Slot 0 = Instrument、Slot 1..15 = FX）の固定長配列 `[Option<Box<PluginSlot>>; MAX_SLOTS]` と、各スロット用の事前確保済みステレオ作業バッファ（`MAX_PLUGIN_BLOCK_FRAMES = 512`）を保持する。
   - **新規FX追加時**: UI/Workerスレッドで新FXプラグイン1基のみを `initialize` & `prepare` し、`AudioCommand::InsertSlot { slot_id, node, new_order }` で送り込む。既存の Slot 0（Ivory）はメモリ上も発音状態も無傷のまま維持される。
   - **並び替え・個別バイパス・低遅延ライブバイパス切替時**: 実行順序を表す小さな値型 `RoutingPlan { active_slots: [u8; 16], len: u8, total_pdc_samples: u32 }` のみを `AudioCommand::UpdateRouting(RoutingPlan)` で O(1) 更新する。
   - **スロット削除・音源差し替え時**: 対象 `slot_id` の `Box<PluginSlot>` を `take()` して `garbage_tx` へ送り、Background I/O スレッド上で非同期に `drop` する。

### 4.3 サブブロック分割ガード・`FTZ/DAZ`・`assert_no_alloc`
1. **可変バッファ長のサブブロック分割ガード**:
   - `cpal`（特に Windows WASAPI や一部 CoreAudio デバイス）が事前指定した `MAX_PLUGIN_BLOCK_FRAMES (512)` を超えるフレーム数（例: `1056 frames`）をコールバックに渡してきた場合、`msk-audio` のラッパ層で必ず `512 + 512 + 32` のサブブロックへループ分割する。
   - 各イベントの `sample_offset` も当該サブブロック先頭基準（`0 .. sub_frames`）へスライス変換して `RealtimeAudioProcessor::process` を呼ぶ。これによりプラグインの固定長内部バッファオーバーラン（セグフォールト）を防ぐ。
2. **Denormal（非正規化数）スパイク防止**:
   - ピアノ弦の減衰末期やリバーブ残響での極小値計算による CPU 急騰を防ぐため、オーディオコールバック先頭で RAII `ScopedDenormalGuard` を生成し、x86_64 では `MXCSR` の `FTZ` (`Flush-To-Zero`) / `DAZ` (`Denormals-Are-Zero`) ビット、aarch64 (Apple Silicon) では `FPCR.FZ` ビットを確実にセットする。
3. **`assert_no_alloc` テスト強制**:
   - 自社コード区間でのオーディオスレッド内ヒープ確保が `0 byte` であることをグローバルアロケータフックにより CI で自動検証する。

---

<a id="sec-5"></a>

## 5. 奏者と配信のタイミング設計

### 5.1 現在の補正と限界

`msk-audio`は実際のコールバック長、取得できたドライバ出力遅延、音源とFXが報告した有効遅延を使い、出力までの時間を推定する。macOSではCoreAudioのデバイス遅延、セーフティオフセット、ストリーム遅延を参照する。音声設定では出力切替後の初回処理前やドライバ情報の取得に失敗した場合、推定値をUnknownと表示する。[測定手順と診断項目](latency-measurement.md)を参照。WindowsでのASIO・WASAPIの取得と検証は別途行う。

[表示更新](../crates/msk-ui/src/controller/timeline.rs)は、ライブ演奏の履歴を入力時刻で一度だけ記録し、手元とViewOnlyがそれぞれの表示時刻で読み取る。押鍵、ペダルの平滑化、SMFの位置と表示範囲は画面ごとに求める。

| 画面 | 基準の遅延 | 手動補正 |
|---|---|---|
| Control・Focus | Monitorのバッファ、ドライバ、有効な音源・FXの遅延 | 曲の補正（SMFのみ） |
| ViewOnly、Masterの送出中 | [Masterで再生中のサンプル位置から測った遅延](../crates/msk-audio/src/broadcast.rs)、Master側の有効な音源・FXの遅延 | OBS補正（ライブとSMF）、曲の補正（SMFのみ） |
| ViewOnly、Masterなし・切断中 | Monitorと同じ | 同上 |

- **Masterの遅延**　配信キューの各サンプルに音声エンジンの通し番号を付ける。配信側のコールバックで、先頭サンプルの生成時刻と再生時刻の差を取り、約100 msで平滑化する。Low latencyのMasterワーカー、キュー、ドライバの待ち時間をまとめて含み、奏者側のドライバ遅延は含まない。再生前とキュー不足の間だけ、予定の先読み量から推定する。機器が再生時刻を返さない場合は1ブロック分とみなす。
- **履歴の保持**　遅い方の画面の表示範囲から、さらに1秒前まで残す。ViewOnlyを後から開いたときや補正値を増やしたときも、過去の押鍵とペダルを再現できる。
- **再生位置の切替**　音声エンジンは再生・停止・シーク・速度変更・ループの折り返し・曲の終わりごとに世代番号を進め、[有効になった時刻](../crates/msk-audio/src/engine.rs)を公開する。折り返しはブロックの途中でも正確な時刻を記録する。各画面は、自分の音がその時刻に達したときに切り替わる。シークバーは操作後すぐ新しい位置を示す。
- **曲頭と曲末**　曲頭は各画面の表示時刻が来るまでノーツを出さない。一時停止と曲末では、それぞれの画面に届く最後の音まで表示を続ける。別の曲を開いたときと緊急消音では直前の表示を打ち切る。
- **プラグイン遅延の変更**　変更前に送り出した音には以前の遅延を使う。Masterワーカー側の変更は画面の更新時に検出するため、境界に数ミリ秒の誤差がある。
- **スリープと遮蔽からの復帰**　表示は毎回現在時刻から計算し、止まっていた時間を後から再生しない。平滑化中のペダルの色も経過時間分を一度に進める。
- **残る制限**　ループで先頭に戻った直後の上昇表示には、直前に鳴っていたB側ではなく、曲データ上でAの前にあるノーツが流れる。鍵盤の押下表示は出音に合う。

<a id="sec-5-1-clock"></a>

#### 機器間の時計差

MonitorとMasterの機器は別々の水晶で動く。補正しないとキューが増減し続け、数分から数十分ごとに配信音が途切れる。[Master側だけ](../crates/msk-audio/src/broadcast/drift.rs)読み取り速度を変え、奏者の音には手を加えない。

- 接続後の2秒間で自然な遅延を測り、それを基準に保つ。ずれが0.25 ms以内なら配信音をそのまま通す。
- 超えた場合は16点の補間で読み取り速度を最大0.2 %変え、約3秒かけて戻す。Masterの機器が速い場合は、最初に3 msの余裕を加える。
- [模擬試験](../crates/msk-audio/src/broadcast/tests.rs)では±300 ppmの時計差で10分間、遅延の変動は5 ms以内、欠落と音切れは0。補正なしでは180 msずれる条件にあたる。別々の実機2台での長時間試験はSYNC-03で行う。

### 5.2 出力別の同期

出力先を `d` とし、イベントを受けた単調時刻を `t_in` とする。各経路がサンプル位置と単調時刻の対応を公開する。以下の時間の単位は秒。

```text
L[d] = (buffer[d] + driver[d] + queue[d] + pdc[d]) / sample_rate[d]
t_emit[d] = t_in + max(0, L[d] - presentation_lead[d] + visual_offset[d])
```

- `buffer`、`driver`、`queue`、`pdc`はその出力に至る重複しないサンプル数。Masterを仮想出力で取り込む場合、奏者の物理出力遅延を足さない。機器の提示時刻から直接得た遅延と同じ区間を二重計上しない。
- **Monitor**では配信用待ち時間を加えない。遅延警告の既定は10 ms。FXのバイパス後も音源が報告する遅延は残る。音源自体が重いときは分離モードを使う。
- **Master**ではPartごとの直列遅延の合計を求め、最も遅いPartとの差だけ他のPartを遅らせる。全体FXの遅延を別に加える。動的変更時は音声と映像へ同一の切替境界を公開する。別デバイスのクロック差はキューの充足率と時刻から監視し、必要時はMaster側で再サンプリングする。
- **映像**はイベント履歴と設定を共有し、各窓が独立した読取位置、表示時刻、押鍵・ペダル状態、投影バッファを持つ。一方の描画が他方のイベントを消費しない。履歴を間引く際は遅い側の表示時刻を考慮し、長時間非表示だった窓の復帰時は状態を再構築する。
- OBSの手動補正（−100〜+300 ms）はViewOnlyだけに加え、ライブとSMFの両方に反映する。正値で映像を遅らせる。未来の打鍵は先読みできないので早める側には限界がある。補正しきれない差は配信用の音声側で調整する。OBSへはMaster専用の出力先または独立チャンネルを用意し、奏者の音を同時に取り込まない。

### 5.3 SMF再生とMIDI State Chase

再生中は出力先ごとのコールバック基準点と表示予定時刻を使う。`song_time = anchor_song + speed × (present_time − anchor_time − L[d] − offset[d])`。曲の手動補正は−200〜+300 ms。ViewOnlyに配信固有の補正を加える場合は一度だけ適用する。シーク・ループ・速度変更では参照時刻の世代を切り替える。ファイル出力は第9節のサンプル基準を使い、機器やOBSの補正値を含めない。

- **シーク / A-B ループ時の MIDI State Chase**:
  - シークやループ折り返し時に `RealtimeAudioProcessor::reset()` を無条件に呼ぶと Ivory の共鳴やリバーブ残響が不自然にブツ切りになるため、通常シークでは `ActiveVoiceBitset`（16ch × 128音）を参照して**現在発音中のノートにのみ `NoteOff` を送出**する（緊急消音用の Panic ボタン押下時のみ `reset()` を実行）。
  - 同時に SMF 読み込み時に事前構築した `CcTimelineIndex` を二分探索し、ジャンプ先ティック時点での最新 `CC64` / `CC66` / `CC67` / `PitchBend` 値を即座に音源およびペダル平滑化フィルタへ再送（Chase）する。

---

<a id="sec-6"></a>

## 6. プラグインチェーンホスト設計（VST3 & AudioUnit & 検疫スキャナ）

現行のVST3選択画面は音源の差し替えと対応エディタを扱う。Part別のVST3・AUインスタンスは[Partの音源](#sec-4-parts)として実装済み。VST3エフェクトの直列挿入は[エフェクトの列](#sec-4-effects)として実装済み。設定の保存と復元は[音の設定ファイル](#sec-10-sound)、VST3とAUの純正画面は[`PluginHandle`](../crates/msk-plugin/src/handle.rs)で共通に扱う。AUエフェクトの選択画面とAUv3専用の画面は未実装。以下は目標仕様を含む。

### 6.1 別プロセス検疫プラグインスキャナ（Out-of-Process Quarantine Scanner）
メインプロセスの起動 `< 0.5秒` と耐クラッシュ性を守るため、プラグインディレクトリの走査は以下の2段階で行う：
1. メインプロセスはバンドルのパスと更新日時（`mtime`）のみを高速チェックし、`{app_data_dir}/plugin_cache.json` にヒットしたプラグインはメタデータ（名前・UID・入出力バス構成・Instrument/FX種別）を即座にロードする（数ミリ秒で完了）。
2. 未キャッシュまたは更新されたプラグインが見つかった場合のみ、バックグラウンドで自身のバイナリを **`midiseokey --scan-plugin <vst3|au> <bundle_path>`** として子プロセス起動し、標準出力 JSON でメタデータを受け取る。
   - 不良プラグインがセグフォールトしても子プロセスが落ちるだけでメインアプリは無傷であり、ブラックリストに記録して次回以降スキップする。
   - Ivory II 等の iLok 未認証ダイアログでブロックした場合はタイムアウト検知し、UI 上で「認証待ち／再スキャン」として非ブロッキング通知する。

### 6.2 `CC88` 高分解能ベロシティの CA-031 ステートマシンと連続カーブ評価
1. **CA-031 準拠 Prefix ステートマシン**:
   - 入力元とチャンネルごとに `pending_cc88_lsb: Option<u8>` を保持する。`CC88 (val)` 受信で `Some(val & 0x7F)` をセットし、直後に `CC64`（ペダル）等の他 CC が割り込んでも破棄せず保持し続ける。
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
- **AU 純正 GUI の 3段階解決**（2と、3に当たるシステム標準の画面を[実装済み](../crates/msk-plugin/src/au_editor.rs)。1は未実装）:
  1. `AUAudioUnit` ブリッジ経由の `requestViewController`（モダン AUv3 互換ビュー）
  2. `kAudioUnitProperty_CocoaUI` からバンドルをロードし `AUCocoaUIBase` (`uiViewForAudioUnit:withSize:`) で `NSView` を生成するレガシー Cocoa 経路（**Ivory II American Concert D** で必須）
  3. カスタム GUI 非搭載 AU 向けに、macOSの `AUGenericView` でパラメータ一覧を表示するフォールバック

### 6.5 プラグイン純正 GUI ウィンドウと `gpui` の共存防護
- **ショートカットキー横取り防止（Focus Guard）**: `NativePluginWindowManager` が開いているいずれかのプラグイン `NSWindow` / `HWND` が OS のフォーカス（`NSApp.keyWindow` / `GetForegroundWindow`）を持っている間は、`gpui` 側のグローバル／アプリキーバインド（`Space` 再生停止等）を無効化し、プラグイン内のプリセット名入力や数値入力を一切妨害しない。
- **Windows Mixed-Mode HiDPI 制御**: `gpui` プロセス自体は `PER_MONITOR_AWARE_V2` で動作させつつ、`IPlugViewContentScaleSupport` を実装していない古い VST3 プラグイン用の `HWND` を生成する瞬間のみ `SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_UNAWARE_GDISCALED)` を適用し、高解像度モニタでのプラグインUI極小化やクリック座標ズレを防止する。

---

<a id="sec-7"></a>

## 7. `gpui` UI・マルチウィンドウ・OBSキャプチャ詳細設計

### 7.1 UI映り込みゼロのマルチウィンドウ設計と解像度固定
- `ControlWindowView` と分離生成される `ViewOnlyWindowView` は、`gpui` の型レベルで `PianoVisualizerElement`以外の UI コンポーネントを一切持たない。[音名・コード名](#names)も同じ描画の一部で、操作には反応しない。
- **解像度プリセット＆位置固定**: フレームレス（`titlebar: None`）の ViewOnly 窓でも OBS のクロップ・レイアウト設定が毎回ズレないよう、コントロール窓側から ViewOnly 窓のクライアント領域サイズ（`1920x1080`、`1920x360`、任意幅×高さ px）とスクリーン座標を数値指定・ロック・次回起動時復元できる。

<a id="sec-7-2"></a>

### 7.2 落下（Falling）・上昇（Rising）の統一座標投影とペダル平滑化（`msk-scene`）
- **座標投影**: 物理押下区間 $[t_{\text{on}}, t_{\text{off}}]$ に基づき、落下モードは未来窓 $[t_{\text{vis}}, t_{\text{vis}} + T_{\text{span}}]$、上昇モードとライブ演奏は過去〜現在窓 $[t_{\text{vis}} - T_{\text{span}}, t_{\text{vis}}]$ を $y_{\text{key}}$ 基準で線形投影する（サスティンペダル `CC64` でバー長を引き伸ばさない）。
- **点滅防止ペダル平滑化**: `CC64` 正規化値 $u \in [0, 1]$ に対し、非対称1次指数平滑化フィルタ（踏み込み $\tau_{\text{attack}} = 0.18\text{s}$ ／ 解放 $\tau_{\text{release}} = 0.52\text{s}$）を適用し、高速なレガートペダル踏み替え時の明滅（フリッカー）を完全に抑止する。
  - **ダーク背景時**: Oklch 色空間（$\Delta L \le 0.035$）で背景グラデーションを穏やかに色調シフト。
  - **アルファ透過時**: 上部空間は完全透明 `(0, 0, 0, 0)` のまま、鍵盤背後 $[y_{\text{key}} - 88\text{px}, y_{\text{key}}]$ にのみ下端アルファ `0.26 * s` → 上端 `0.0` のアンビエントグロウ帯を描画。

#### Part別の表示

`Color by part`では演奏Partの順に自動配色し、「光の弦」の丸・四角・ひし形を一覧にも表示する。元のトラック番号とチャンネル番号は維持する。非表示にしたPartの番号は詰めず、表示中のPartが使うチャンネルのペダル値だけを背景に反映する。
- **個別指定**　[Style画面](../crates/msk-ui/src/control_view/part_style.rs)で色と記号を独立に変更する。各項目の`Auto`は現在の自動配色モードに従う。手動色はテーマのパレットに依存せず、極端な明暗でも強弱を示せるようOklchの基準明度を0.46〜0.82に収めてからベロシティに応じて変化させる。記号は「光の弦」の打鍵点を塗り、離鍵点を輪郭で描く。従来のバーは色のみ反映する。
- **保存と再生**　[ライブ設定](../crates/msk-ui/src/controller/appearance.rs)はPart IDで対象を特定し、`midi-inputs.json`に色を`#RRGGBB`、記号を`Round`・`Square`・`Diamond`で保存する。未知の値は該当項目だけ自動表示に戻す。録音元を照合できる曲は読み込み時に現在の設定をコピーする。ファイル側の変更は開いている曲だけに適用し、ライブ入力の変更やMIDIへの書き戻しは行わない。
- **描画**　色の変換は設定の適用時に行い、ライブ入力の経路や音声処理を変更しない。ControlとViewOnlyは共通の設定から[色と記号を解決](../crates/msk-scene/src/projector.rs)する。打鍵強度、CC11、ペダル、減衰の計算は従来どおり。動画にも同じ設定を使う。
- **同音の配置**　「光の弦」は[鍵盤からの時間距離](../crates/msk-scene/src/strings/lanes.rs)で重なる区間をまとめ、鍵幅を再生、外部MIDI、PC鍵盤の順に、各入力内ではPart順に分ける。チャンネル配色時は同一Part内の異なるチャンネルも分ける。単独演奏では同じ鍵の連打でもソートを省き、各画面の作業領域を再利用する。
- **押鍵と余韻**　鍵盤本体は最も強い押鍵の色を使う。鍵盤際は各弦の位置に押鍵中だけ白い記号を置き、離鍵後は光だけを減衰させる。ペダルは弦の長さを変えない。同じPartが連打したときは押鍵を優先する。再生・外部MIDI・PC鍵盤のCC64とCC11は別々に保持し、外部MIDIは割り当て後のチャンネルごとに扱う。

<a id="names"></a>

#### 音名・コード名（EXP-05）

手元、ViewOnly、動画のそれぞれで、音名とコード名を個別に表示できる。初期値はすべて非表示。

- **対象**　画面の鍵盤で押されている鍵。非表示のPartは除き、曲とライブ演奏は合わせて判定する。ペダルで伸びている音は含めない。音名は鍵の色と同じフレームで変わる。
- **コード名の確定**　[判定](../crates/msk-scene/src/chord.rs)は、押している鍵が50 ms変わらなかった時点で確定し、離鍵後も0.4秒残す。指ごとの打鍵・離鍵のずれで途中の和音名が点滅するのを防ぐ。曲は50 ms先まで分かるため、和音がそろった瞬間に表示する。
- **時刻だけで決まる計算**　前のフレームの状態を持たず、表示時刻の前後のノーツから毎回求める。シーク、A–Bループ、途中で開いたViewOnly、動画のどれでも同じ結果になる。手元はMonitor、ViewOnlyはMasterの時刻に従う。
- **読み方の優先順**　最低音を根音とする和音、転回形、別の低音に乗る三和音・七の和音（`F/G`）、5度を省いた七の和音の順に選ぶ。異なる音が3つ未満、または一般的な名前がなければ表示しない。根音と5度だけの`D5`は、鍵の音名と区別できないため採用しない。
- **つづり**　和音の構成音は度数に合わせる（B7の3度は`D♯`）。調は判定しない。中央のハは`C4`。
- **描画**　配置は[共通](../crates/msk-ui/src/visualizer/names.rs)で、文字だけを画面はgpui、動画は[CoreText](../crates/msk-ui/src/offscreen/letters.rs)で描く。背景に左右されないよう暗い縁を付け、ChromaKeyでは縁も不透明にする。画面では文字を画素に揃え、同じ字を位置ごとに作り直さない。揃える前は、新しい和音の描画に最大8 msかかった。[計測](latency-measurement.md#names)
- **保存**　手元とViewOnlyは`display.json`、動画は`export.json`。

### 7.3 OS別の OBS キャプチャ挙動と防護策
1. **macOS（ScreenCaptureKit アルファ透過＋裏窓フリーズ防止）**:
   - `gpui` の `WindowBackgroundAppearance::Transparent` に加え、生成された ViewOnly `NSWindow` に対して `objc2-app-kit` 経由で **`ns_window.setHasShadow(false)`** を明示適用する。これにより macOS WindowServer が上昇ノーツの外周に動的な黒ドロップシャドウを焼き込む現象を防止する。
   - **Occlusion / App Nap 停止防止**: 1モニター環境で ViewOnly 窓の上に Ivory の大型 GUI 窓や他アプリが完全に重なった（Occluded）際、macOS が省電力機構で描画コールバックを停止して OBS 映像がフリーズするのを防ぐため、ViewOnly 表示中・再生録音中は `NSProcessInfo` で `NSActivityUserInitiatedAllowingIdleSystemSleep | NSActivityLatencyCritical` トークンを保持し、`CVDisplayLink` が Occlusion 抑制された場合は高精度タイマー駆動へ自動フォールバックして ViewOnly サーフェスを更新し続ける。
2. **Windows（アルファ透過検証とクロマキー単色フォールバック）**:
   - Windows の OBS 標準「ウィンドウキャプチャ（WGC）」は OS 仕様上アルファ透過を保持せず、`gpui` の DirectComposition スワップチェーンに対する透過取り込みは OBS「ゲームキャプチャ（透明度を許可）」のフック互換性に依存する（Phase 1で実機検証予定）。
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
   - `.wav` 録音では2秒おきに音声をディスクへ同期してからヘッダのサイズを更新し、途中で強制終了しても開けるファイルを残す。次回起動時には実ファイル長からヘッダを自動修復する。4 GiBを超えるとRF64へ切り替える。詳細は[長時間録音と復旧](#wav-recovery)。

<a id="sec-8-1"></a>

### 8.1 複数PartのMIDI保存

[録音ワーカー](../crates/msk-midi/src/recording.rs)は入力設定の適用時に、Part ID・名前・並び順と録音対象を同じ受信境界で受け取る。名前が同じ機器でもIDで区別する。ルーターが別体ペダルのCCを送り先のチャンネルにコピーするため、ペダルは演奏と同じトラックに入る。再生中のSMFは録音に含めない。

- **共通の時間軸**　通常録音はRecord時点を全Partの起点にし、Stopまでの休符を保持する。停止時の押鍵、ペダル、ピッチベンドは[書き出し用のコピー](../crates/msk-midi/src/recording/export.rs)でのみ解放する。遡り保存は全Partを通した先頭のイベントを起点にする。
- **ファイル構成**　[SMFライター](../crates/msk-midi/src/smf.rs)が960 PPQNに変換する。イベントのあるPartが1つなら名前付きのFormat 0、複数ならFormat 1の先頭にテンポ専用トラックを置き、Part順に演奏トラックを並べる。CC88と後続ノートは同じtickでも受信順を守る。単一Partで別体ペダルを使わない場合は複数の受信チャンネルを1トラック内に保つ。
- **PC鍵盤**　外部入力とは別の演奏トラックを作る。外部入力の使用チャンネルを調べ、PC鍵盤には空きチャンネルを使う。16チャンネルすべてが使用中の場合はCh.1を共有する。
- **遡り保存**　[割り当て履歴](../crates/msk-midi/src/recording/tracks.rs)には、設定変更後の最初のイベントの通し番号とPart ID・名前・順序を記録する。担当Partが変わるチャンネルは変更前に解放する。書き出し用コピーで時刻順に並べる前に各イベントのPartを決めるため、同時刻の離鍵と打鍵も区別できる。[切り出し](../crates/msk-midi/src/retrospective/recent.rs)では履歴の先頭をまたぐ押鍵・ペダル・CC88を引き継ぐ。同一IDは最新の名前を使う。異なるPartが同じチャンネルを使っていた場合は、空きがあれば別チャンネルに分ける。
- **復旧**　[WAL v2](../crates/msk-midi/src/wal.rs)は16バイトのイベント形式を維持し、割り当ての変更を次のイベント群の直前に独立したCRC32付きフレームで保存する。破損や途切れを検出したら、その直前までの完全なフレームを使う。復旧時は[書き出しスレッド](../crates/msk-midi/src/recording/export.rs)がPart別にトラックを再構成し、残った押鍵・ペダル・ベンドを最後のイベントの1 ms後に解放する。旧形式のWALは従来どおり単一トラックに復元する。
- **録音元の照合**　新規録音と割り当て付きWALからの復旧では、トラック先頭のSequencer Specificメタイベントに `0x7D`、`midiseokey:part`、版番号1、Part IDのSHA-256の先頭16バイトを保存する。OSの機器IDを直接書き出さず、別の録音との照合ができる。トラック名は通常のメタデータとして残る。複製されたトラックは別の再生Partとする。未対応の曲は元のトラックとチャンネルで識別する。読み込みでライブ入力設定は変更しない。
- **再生**　Note Onがある組だけを一覧に載せる。チャンネルを共有する曲ではペダルなどの制御は共通のまま、押鍵の表示とCC88はトラック・チャンネル別に扱う。[SMF読込](../crates/msk-midi/src/smf.rs)で打鍵・離鍵に対応するCC88を確定し、[再生時](../crates/msk-audio/src/scheduler.rs)にはシークやループの開始位置に依存せず再現する。Partの非表示は両画面の投影だけに適用する。曲別の表示設定は保存せず、ファイルを開くたびに既定の表示を適用する。

<a id="sec-8-2"></a>

### 8.2 ライブWAV録音（Phase 2）

- **取り出し位置**。個別WAVは各Partの音源・FX後、Master WAVはミックスと全体FX後のPCMから作る。分離したMonitorの音、試聴用音量、OBSの映像補正は含めない。全体FXの有無により個別ファイルの単純和とMasterは異なり得る。
- **共通の開始・停止**。録音操作に共通時刻を付け、MIDIと各PCMのサンプル位置に変換する。各ファイルで経路ごとの遅延を補正し、停止後に残る遅延分を読み出す。同じ起点・長さで保存し、未発音部分は無音を保持する。
- **書き込み**。ブロック番号付きの事前確保済みPCMを有界キューへ渡し、ワーカーで24 bit PCMまたは32 bit floatを保存する。容量不足、書き込み失敗、キューあふれでは欠落位置と対象を報告する。失敗したファイルを完成扱いにせず、MonitorとMIDI録音を待たせない。

#### Masterの録音（実装済み）

[書き込みスレッド](../crates/msk-audio/src/recording.rs)がMasterのFX後・出力フェーダー前のPCMを読む。録音していない間、音声スレッドはこのPCMをコピーしない。

- **位置合わせ**。録音操作の時刻をテレメトリのアンカーでサンプル位置に変換し、Masterの遅延を足す。停止時も同様に変換し、音源とFXの中に残る音が届くまで待つ。打鍵音はMIDIの時刻より最大1バッファ後ろに入る。
- **キュー**。262,144フレーム（48 kHzで約5.4秒、192 kHzで約1.3秒）。書き込みがこれ以上遅れると、欠けた区間を無音で埋めて以降の位置を保つ。
- **ファイル**。録音中は`rec_<開始時刻>.wav.part`、完了後は`rec_<開始時刻>_0.wav`。同時に録ったMIDIも同じ名前になる。欠落、2秒以上の出力停止、書き込み失敗があれば`.incomplete.wav`として残し、理由を表示する。
- **All notes off**。取り消した区間は無音として書き、欠落に数えない。
- **録音中の制限**。WAVの録音中は出力機器とMonitor方式を変更できない。プラグインの遅延が開始時と停止時で異なる場合は、MIDIとずれる可能性を保存時に表示する。
- **残る制約**。WAVは出力機器のクロック、MIDIはOSのクロックで進む。長い録音では両者の差だけ終端がずれる。録音開始時に鳴っていた音は、最初の1バッファが無音になることがある。

<a id="wav-recovery"></a>

#### 長時間録音と復旧（実装済み）

[WAVファイルの処理](../crates/msk-audio/src/recording/wav.rs)はすべて書き込みスレッドか起動時のバックグラウンド処理で行い、音声スレッドを待たせない。

- **定期更新**。2秒ごとに、音声の書き込み、ディスクへの同期、ヘッダ更新の順に行う。ヘッダが示す長さの音声は必ず先に同期される。複数ファイルでは1つずつ処理し、間にキューを読む。同期に時間がかかる保存先では、次の更新まで所要時間の20倍を空ける。
- **4 GiB超**。先頭に28バイトの`JUNK`を予約し、サイズが32ビットを超えたら`ds64`に置き換えてRF64（EBU Tech 3306）にする。音声の位置は動かない。超えない録音は通常のRIFFのまま。
- **復旧**。起動時に`recordings/`の`rec_*.wav.part`を調べ、形式を確認して実ファイル長からヘッダを直し、`.recovered.wav`へ改名して画面に知らせる。書きかけの最終フレームは捨てる。録音中のファイルは排他ロックを持つため、同時に起動した別のアプリは触れない。排他ロックが使えない保存先のファイルは復旧せず残す。

| 障害 | 残るファイル | 復旧 |
|---|---|---|
| アプリの強制終了 | `.wav.part` | 次回起動時に自動。失うのは書き込み前の最大64 KiB（48 kHz・24 bitで約0.2秒）と処理待ちの音 |
| 電源断・OSの停止 | `.wav.part` | 次回起動時に自動。最後の同期まで（通常は約2秒前）を保証する |
| ディスク満杯・書き込み失敗 | `.incomplete.wav` | 不要。書けた範囲を再生できる |
| 書き込みの遅れ | `.incomplete.wav` | 欠けた音は戻らない。無音で埋め、以降の位置を保つ |
| ヘッダの破損 | `.wav.part` | 自動復旧できない。変更せずに残し、理由を表示する |

#### Part別の録音（実装済み）

- **取り出し**。[Partの処理](../crates/msk-audio/src/monitor/parts.rs)が、経路間の遅延補正後・加算前のPCMを経路ごとのキューへ渡す。全ファイルは同じフレームで始まり、同じフレームで終わる。32 bit floatでは各ファイルの和がMasterと一致する。キューはPart別の音源を割り当てたときに、経路ごとに約2 MiBを確保する。
- **対象**。専用の音源を持つPartと、共有音源の経路。DirectとLow latencyの両方で保存できる。共有音源のPart、PC鍵盤、再生曲は音源の中で混ざるため分離できない。専用音源のPartがなければMasterだけを保存する。
- **ファイル**。Masterは`rec_<開始時刻>_0.wav`、共有音源は`rec_<開始時刻>_shared_0.wav`、Partは`rec_<開始時刻>_part<番号>_<名前>_0.wav`。番号はParts画面の並び順。ファイル名に使えない文字は置き換える。
- **失敗**。欠落と書き込み失敗はファイルごとに判定する。1つが失敗しても残りの録音を続ける。

---

<a id="sec-9"></a>

## 9. 等速映像エクスポート（MOV / MP4）& WAVバウンス設計 *(Phase 2)*

### 9.1 プラグイングラフの排他所有権移譲とスピーカー試聴モニタ
ファイル書き出しでは対象Partの音源・FXとMasterをまとめて排他利用する。内蔵モニターの経路とは所有権を分ける。

1. **開始**。再生位置、Part設定、表示設定を固定する。録音・配信が対象グラフを利用中なら競合を伝え、実行中の処理を勝手に止めない。ブロック境界で書き出しワーカーへグラフを渡す。
2. **実行**。WAVは高速処理または1x、動画も同じ速度を選べる。試聴を有効にした場合だけPCMのコピーを出力し、ライブ入力や試聴音量はファイルに混ぜない。
3. **終了**。成功、キャンセル、エラーの各経路でグラフを元の所有者へ返し、次の演奏ができることを確認する。完成前のファイルは一時名で管理する。

#### WAV書き出しの実装（EXP-01）

- **音源**。複製を開かず、[Low latencyのMasterワーカー](../crates/msk-audio/src/monitor.rs)が持つ共通の音源とエフェクトで[曲を処理](../crates/msk-audio/src/export.rs)する。Directの場合は先に切り替え、終了後に戻す。奏者には内蔵ピアノが鳴り続け、音声コールバックに処理は増えない。
- **競合**。WAV録音中とMasterの送出中は開始できない。書き出し中は、Monitorの切り替え、音源・エフェクト・音声設定の変更を断る。MIDI録音は続けられる。
- **先頭**。直前の演奏の余韻が消えるまで空回しし、申告遅延と同じサンプル数を捨ててから書く。
- **末尾**。曲の終わりから0.5秒以上が過ぎ、直近0.25秒が−70 dBFS未満になったら終える。上限は15秒。最後の0.5秒だけにコサインフェードをかけ、曲の本体には及ばない。
- **試聴**。Real timeのときだけ選べる。ファイルへ書く音の写しを[専用のキュー](../crates/msk-audio/src/monitor/listen.rs)で音声コールバックへ渡し、奏者の音に足す。ファイルとMasterには入らない。0.1秒ためてから鳴らし、開始・停止・途切れは10 msでフェードする。キューがあふれた分は試聴だけから捨て、書き出しは待たせない。コールバックではメモリを確保しない。
- **進捗**。WAVは音、動画は完成した絵の割合を示す。残り時間は経過時間からの概算。末尾の残響と仕上げの間は「Finishing…」と表示する。
- **失敗**。理由を示し、同じ曲が開いていれば同じ保存先でやり直せる。音源は必ず奏者へ返す。
- **異常終了**。書き出し中は[控え](../crates/msk-ui/src/export_remains.rs)を設定フォルダの`exports`に置き、ロックしておく。次回起動時にロックのない控えがあれば、記録された一時ファイルを消して知らせる。名前の形が合わないファイルには触れない。保存先のドライブがなければ控えを残し、次の起動で試す。
- **スリープ**。書き出し中はMacの自動スリープを止める。画面は消えてよい。
- **ファイル**。同じフォルダの`.wav.part`に書き、完成後に指定名へ置き換える。取り消し、失敗、アプリの終了では一時ファイルを消し、元のファイルを残す。
- **対象外**。Part専用の音源、曲頭の余白、VST3のオフライン処理モード。

VST3には、処理を止めても押鍵を忘れない製品がある。[リセット](../crates/msk-plugin/src/vst3_events/held.rs)後の最初のブロックで、残った押鍵とペダルを必ず解放する。All notes offとMonitorの切り替えにも効く。

#### 動画の書き出しの実装（EXP-03、macOS）

- **音**。WAVと同じ処理で作り、遅延補正とフェードを済ませた音を[動画のライター](../crates/msk-ui/src/movie.rs)へ渡す。MOVの音は24-bit WAVと全サンプルが一致する。
- **時間軸**。下の設計にある1xの同期制御は使わない。音のサンプル数だけを基準にし、フレーム$k$の絵は$S_{k+1}$までの音が届いたら描く。書き出しの速さは同期に影響しない。
- **長さ**。音と絵の長い方に合わせる。音が先に終われば無音を、絵が先に終われば鍵盤だけの絵を足す。
- **スレッド**。描画とエンコードは専用スレッドで行う。処理が遅れたら音の生成を待たせるので、メモリは増え続けない。Real timeでは音を最大60秒ためて、4Kの処理が等速に届かなくても音源と試聴のペースを保つ。奏者側の音声コールバックと画面は待たない。
- **渡す順序**。音と絵は、[AVAssetWriter](../crates/msk-ui/src/movie/writer.rs)が受け取れる方から渡す。片方の受け入れを待ってもう片方を止めてはいけない。macOSは続きの音が届くまで絵を受け取らないことがあり、互いに待って停止する。
- **形式**。H.264 High、BT.709、60 fps、1080pは24 Mbps、4Kは68 Mbps。AACは320 kbpsで、48 kHzまたは44.1 kHz。再生情報はファイルの先頭に置く。
- **後始末**。同じフォルダの`.part`に書き、完成後に置き換える。取り消しの合図は動画スレッドへ直接届く。アプリの終了待ちは200 msまでなので、エンコーダを閉じる前に一時ファイルを消す。
- **異常時**。エンコーダが30秒間何も受け取らなければ失敗として終え、音源を奏者へ返す。
- **残り**。Windowsの動画出力は未実装。

### 9.2 PDC プリロール破棄・0.5秒ルックアヘッドフェードアウト・1x ロックステップ制御

```mermaid
sequenceDiagram
    participant Pacer as 1x Wall-Clock Pacer
    participant Arena as Part graphs and Master
    participant Fifo as 0.5s Lookahead PCM FIFO
    participant GPU as OS-Native Offscreen GPU<br/>(Metal / D3D11 + CoreText / DirectWrite)
    participant Mux as Hardware Video/Audio Muxer<br/>(MOV+PCM24 / MP4+AAC)

    Note over Pacer,Arena: Step 0: PDC Pre-Roll Discard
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
   - チェーン合計遅延が $N_{\text{PDC}}$ サンプルある場合、プラグインの最初の $N_{\text{PDC}}$ サンプル出力は内部バッファの初期無音である。そのため映像フレーム $k = 0$ (`PTS = 0`) を開始する直前に、まず 1x ペースを維持したまま曲頭イベントを投入して $N_{\text{PDC}}$ サンプル分だけオーディオチェーンを空回しし、その出力 PCM を破棄する。$N_{\text{PDC}} + 1$ サンプル目からを音声 `PTS = 0` として記録することで、高遅延FX使用時も動画先頭から 音声と映像の基準時刻を合わせる（任意の曲頭無音余白 `pre_roll_sec`、例 `0.5秒` の付与にも対応）。
2. **ドリフトゼロのサンプル進行**:
   - フレーム $k$ の累積サンプル境界を $S_k = \lfloor k \cdot f_s / \text{fps} + 0.5 \rfloor$、当フレーム処理サンプル数を $N_k = S_{k+1} - S_k$（内部で `<= 512` サンプルのサブブロックに分割）とし、長時間動画でも累積 A/V ドリフトを厳密に `0` に保つ。
3. **0.5秒 PCM ルックアヘッド FIFO によるストリーミング・フェードアウト**:
   - ストリーミング圧縮エンコーダへ一度送った音声は後から遡ってフェードアウトできないため、Muxer の手前に常時 **`0.5秒` 分（48kHz ステレオ `f32` で約 `192 KB`）の FIFO リングバッファ**を置く。
   - 曲末の終了条件（① 最後のノーツバーが画面上端を通過 かつ ペダル平滑化値 $s_k < 0.005$、および ② 直近 `250ms` ピークが `-70 dBFS` 未満に減衰、または `max_post_roll_sec` 到達）が成立した瞬間、FIFO 内に残っている未送出の末尾 `0.5秒` 分の PCM にインプレースでコサインフェードアウトを適用してから Muxer へフラッシュする。

### 9.3 GPU ゼロコピーオフスクリーン描画・HUDテキスト合成・2プリセット出力

#### 固定時刻の映像描画（EXP-02、macOS）

- **絵の決まり方**。[フレーム番号](../crates/msk-ui/src/controller/video.rs)と、開始時に写し取った曲・Part設定・表示設定だけで決まる。時刻は$S_k$から求める。ペダルの光は曲頭から1/60秒刻みで先に計算するため、描く順序や回数で変わらない。
- **長さ**。最後のノーツと余光が消え、ペダル平滑値が0.005未満になるまで。その後も音が続く場合は、鍵盤だけの絵を返す。
- **画面との共通化**。ノーツの選択、座標の計算、図形の描画は画面と同じコードを通る。違いは[描き先](../crates/msk-ui/src/visualizer/canvas.rs)だけで、画面はgpui、動画は[図形の一覧](../crates/msk-ui/src/offscreen.rs)になる。
- **描画**。図形の一覧を[専用のMetalキュー](../crates/msk-ui/src/offscreen/metal.rs)で描く。gpui 0.3の画面外描画は検査用の機能でしか使えないため、角丸、グロウ、グラデーションの[シェーダ](../crates/msk-ui/src/offscreen/shapes.metal)を同じ計算式で持つ。gpuiの更新時は見た目を比べ直す。
- **大きさ**。1080pと4Kは同じ1920×1080の配置を使い、4Kは2倍の密度で描く。ウィンドウは使わない。
- **背景**。Transparentを選んでいる場合はDarkで描く。ChromaKeyはそのまま使う。
- **音名・コード名**。画面と[同じ判定と配置](#names)で描く。CoreTextで作った文字の濃淡を図形の一覧と一緒に渡し、同じシェーダで重ねる。
- **残り**。Windowsの描画は未実装。

#### 出力まで含めた設計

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

<a id="sec-10"></a>

## 10. 設定データ・プリセット管理スキーマ

OSの設定ディレクトリ内の `midiseokey` に、音声出力を `audio-output.json`、配信窓を `view-only.json`、ライブ入力を `midi-inputs.json` として保存する。

[ライブ入力の設定](../crates/msk-ui/src/input_preferences.rs)は `version = 1` と `layout` を持つJSON。割り当ての適用成功時とミキサー変更時に、容量1のキューに最新状態を入れる。書き込みはバックグラウンドでまとめ、検証してから同じディレクトリの一時ファイルを同期して置換する。終了時に最後の書き込みを待つ。起動時に破損や未対応版を検出した場合は上書きを止め、警告を表示してその回の手動設定を受け付ける。

<a id="sec-10-sound"></a>

### 10.1 音の設定ファイル（FX-03）

[音の設定](../crates/msk-ui/src/sound_file.rs)は、共通の音源と全エフェクト、専用音源を持つ全Part、ピアノの音量、タッチを1つのJSONにまとめる。`song.mid`の音は隣の`song.midiseokey`に置く。曲がなければ保存先を尋ねる。

```json
{
  "version": 1,
  "piano_volume": 48,
  "touch": "Linear",
  "shared": {
    "effects": [
      { "plugin": { "format": "Vst3", "uid": "vst3:…", "name": "Pro-Q 4", "vendor": "FabFilter",
                    "state": { "component": "<base64>", "controller": "<base64>" } },
        "label": "低音を抑える", "on": true, "mix": 0 },
      { "on": true, "mix": 22 }
    ]
  },
  "parts": [{ "id": "…", "name": "Synth", "instrument": { "…": "…" }, "effects": [] }]
}
```

`instrument`がなければ内蔵ピアノ、`plugin`がなければ内蔵リバーブを表す。

- **プラグインの状態**　VST3はコンポーネントとコントローラーの状態を別々に保存する。AUは`kAudioUnitProperty_ClassInfo`をバイナリplistにし、`component`に入れる。[状態の型](../crates/msk-plugin/src/state.rs)は中身を解釈しない。取得と復元はUIスレッドで行い、復元したプラグインは準備が終わってから音声側へ渡す。
- **見つからないプラグイン**　[制御側](../crates/msk-ui/src/controller/instruments.rs)が識別子と状態を読み込んだまま保持し、次の保存でも同じ内容を書く。音源は内蔵ピアノで代替し、エフェクトは素通しにする。Retryで再スキャンし、同じスロットに戻す。
- **読み込みの時機**　[曲を開いたとき](../crates/msk-ui/src/controller/sounds.rs)、プラグインや専用音源を使っていなければ自動で適用する。使用中なら確認を求める。WAVの録音中、Low latency、Monitorの切り替え中は読み込まない。
- **前回の音**　プラグインを使って終了すると、OSの設定ディレクトリの`midiseokey/last-sound.midiseokey`に残す。次回は画面で提案するだけで、自動では読み込まない。起動の遅れと、不良プラグインによるクラッシュの繰り返しを避けるため。
- **Partの照合**　Part ID、同じ名前の順に対応先を探す。対応先がないPartの設定は、次の保存でも残す。
- **書き込み**　同じディレクトリの一時ファイルを同期してから置換する。状態を取得できないプラグインが1つでもあれば保存を中止し、元のファイルを残す。新しい版のファイルは読み込まず、その旨を表示する。

### 10.2 セッション全体の設計例

以下は計画中の設計例で、現行アプリが読み込む設定ファイルではない。機器固有の設定と、曲に紐づくPart・トラック対応、色・記号を分ける。音源とエフェクトの状態は10.1で扱う。セッションがないMIDIも既定値で開けるようにする。

```toml
schema_version = 2
[audio]
driver = "CoreAudio"               # "CoreAudio" | "ASIO" | "WASAPI"
device_name = "Universal Audio Thunderbolt"
sample_rate = 48000
buffer_size = 128
pdc_warning_threshold_ms = 10.0
live_bypass_high_pdc_fx = false
playback_av_offset_ms = 0.0        # SMF再生時の微調整 (-200..+300)
live_obs_visual_offset_ms = 0.0    # ViewOnlyの映像追加オフセット。ライブとSMFに共通 (-100..+300)

[midi]
retrospective_seconds = 120

[outputs]
monitor_mode = "BuiltIn"
master_device = "Stream Out"

[[parts]]
id = "piano-a"
name = "Piano"
input_device_id = "keyboard-a"
input_channel = 1                  # 表示・保存は1起点、内部では0起点
key_range = [21, 108]
smf_track = 1
color = "#EFBE68"
marker = "Round"
record_midi = true
record_wav = true
gain_db = 0.0
pan = 0.0
mute = false
solo = false

[[parts]]
id = "strings-b"
name = "Strings"
input_device_id = "keyboard-b"
input_channel = 1
key_range = [21, 108]
smf_track = 2
color = "#38BDF8"
marker = "Square"
record_midi = true
record_wav = true

[curves]
link_visual_to_audio = false
audio_control_points = [[0.0, 0.0], [0.45, 0.52], [1.0, 1.0]]
visual_control_points = [[0.0, 0.08], [0.5, 0.58], [1.0, 1.0]]

[visual]
flow_mode = "Rising"               # "Rising" | "Falling"
time_span_sec = 2.4
coloring_mode = "Velocity"         # "Velocity" | "Track" | "Channel" | "Part"
theme = "ObsidianGold"
background_mode = "Transparent"    # "Dark" | "Transparent" | "ChromaKey"
chroma_key_hex = "#00FF00"
fps_cap = 0                        # 0 = Native VSync (120/240Hz), 60 = Stream Cap
# 音名・コード名はdisplay.jsonに保存（手元とViewOnlyで別々）

[view_only_window]
preset_size = [1920, 1080]         # OBSレイアウト維持用の固定ピクセルサイズ
remember_position = true
last_origin = [100, 100]

[export]                           # Phase 2: 等速映像エクスポート設定
format_preset = "YouTubeMovPcm24"  # "YouTubeMovPcm24" | "SnsMp4Aac"
resolution = [1920, 1080]          # [1920, 1080] | [3840, 2160]
fps = 60
names = { notes = false, chord = false }  # 書き出し映像の音名・コード名
pre_roll_sec = 0.5
max_post_roll_sec = 15.0
monitor_audio_during_export = true
```

---

<a id="sec-11"></a>

## 11. 検証計画

最初に内蔵音源での実測値を取り、物理キーボード2台の同時入力を確認する。同一機種2台、同じチャンネル・音高、片側のみのペダル、抜線と再接続、録音後の機器なし再生を含める。手順と完了条件は[実装一覧](implementation.md)のLAT・MIDIを参照。

1. **ウィンドウ透過・裏窓描画・プラグインGUI同居**:
   - **macOS**: `gpui` ViewOnly 透過窓（`hasShadow = false`）の上に Ivory 純正 GUI を完全に重ねた Occluded 状態で、ScreenCaptureKit 経由の OBS 映像が 60/120fps で一切フリーズせず黒フチも出ないことを検証する。
   - **Windows**: `gpui` DirectComposition 窓に対する OBS ゲームキャプチャ透過可否を実機確認するとともに、クロマキー単色フォールバック時のスピル抑制グロウが OBS クロマキーフィルタで色残りなく抜けることを検証する。
2. **リアルタイムオーディオスレッド安全性・耐クラッシュテスト**:
   - `assert_no_alloc` 有効下での再生・打鍵・非破壊FXルーティング更新・MIDI State Chase テストに加え、`cpal` からの変則バッファサイズ（例: `17`, `513`, `2048` frames）注入に対するサブブロック分割境界テスト、`--scan-plugin` への意図的クラッシュダミープラグイン投入テストを CI で自動実行する。
3. **VST3 双方向同期 & Ivory 実機互換テスト**:
   - VST3 純正 GUI ツマミ操作（`IComponentHandler::performEdit` → SPSC → `inputParameterChanges`）によるリアルタイム音色変化、動的 `kLatencyChanged` 追従、CA-031 `CC88` + `CC64` 同時踏み込みステートマシン、および Ivory (AU / VST3) ステート保存復元の往復検証を実施する。
4. **出力別の遅延と同期**。同じ入力をMonitorとMasterに送り、Masterだけに4096サンプルの遅延を加える。奏者の出音と手元の表示が変化しないこと、OBSにMasterだけが入りViewOnlyと±1フレーム以内で合うことを確認する。SMF再生でも実施し、曲頭・中間・曲末のずれと欠落を記録する。
5. **ファイル出力**。既知の打鍵とインパルスを使い、MIDI・個別WAV・Master WAVの開始位置、補正後の音声サンプル位置、映像の該当フレームを照合する。残響、末尾フェード、途中キャンセルと書き込み失敗も確認する。

<a id="packaging"></a>

### 11.1 自動テストと配布物

[1つのワークフロー](../.github/workflows/build.yml)が、macOSとWindowsでテストと配布物の作成を並行して行う。配布物は[`cargo xtask dist`](../xtask/src/dist.rs)が作り、手元でも同じものができる。

- **macOS**　Apple SiliconとIntelの両方で動く1つのアプリにまとめ、pkgとzipにする。署名は開発者を示さない簡易なもので、公証は受けていない。
- **Windows**　Visual C++のランタイムを含めてビルドし、インストーラとzipにする。インストーラは管理者の権限を求めず、使う人のフォルダに入れる。
- **確認**　できたインストーラで実際に入れ、入ったアプリの自己診断を実行する。画面、音声機器、プラグインは、GitHubのコンピュータでは確認できない。
- **リリース**　`v0.1.0`のようなタグで、テストと配布物の両方が成功したときだけ下書きを作る。公開は人が行う。
- **アイコン**　隣り合う3つの黒鍵を頭文字のmに見立て、デモ曲の左手と右手の色で光らせた。[SVG](../packaging/icon/midiseokey.svg)を変えたら`cargo xtask icons`でmacOS用とWindows用のファイルを作り直し、一緒にコミットする。Windowsではリソース番号1のアイコンがウィンドウにも使われる。
- **録音の保存先**　Finderやスタートメニューから起動すると作業フォルダが定まらないため、ミュージックフォルダの`midiseokey`に固定した。

## 12. 今後実装する機能

各行のIDは[実装チェックリスト](implementation.md)に対応する。チェック状態と個々の完了条件はそちらで管理する。

| 優先度 | ID | 機能 | 主な実装箇所 |
|---|---|---|---|
| P0 | [LAT](implementation.md#lat) | 実機遅延の計測、バッファと出力遅延の診断、音切れ検出 | msk-audio、msk-ui |
| P0 | [PART](implementation.md#part) | Part管理、鍵域・チャンネル・外部ペダルの振り分け | msk-core、msk-ui |
| P0 | [MIDI](implementation.md#midi) | 独立した複数のMIDIキーボードの同時接続、切断処理、Part別MIDI録音・遡り・復旧・再生 | msk-midi、msk-audio |
| P1 | [VIS](implementation.md#vis) | Part別の色・記号・表示、設定保存、同音の描き分け | msk-scene、msk-ui |
| P1 | [OUT](implementation.md#out) | MonitorとMasterの分離、配信用出力先とメーター | msk-audio、msk-ui |
| P1 | [SYNC](implementation.md#sync) | 出力別の表示時刻、OBS同期、クロック差の補正 | msk-audio、msk-scene、msk-ui |
| P1 | [WAV](implementation.md#wav) | 個別・全体WAV、MIDI同時録音、長時間録音の保護 | msk-audio、msk-midi、msk-ui |
| P1 | [FX](implementation.md#fx) | Part別音源、VST3エフェクト、編集と復元 | msk-plugin、msk-audio、msk-ui |
| P2 | [EXP](implementation.md#exp) | WAV書き出し、動画書き出し、試聴とキャンセル | msk-audio、msk-ui（動画）、msk-scene |
| 拡張 | [EXT](implementation.md#ext) | 外部MIDI出力、カスタム音源、表示・配信環境の追加 | msk-midi、msk-plugin、msk-ui |

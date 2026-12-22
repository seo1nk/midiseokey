# midiseokey 実装チェックリスト

2026-12-22 · [PRD](prd.md) · [詳細設計](architecture.md) · [操作ガイド](../README.md)

**次はSYNC-03の実機でのOBS録画による同期検証。FX-04の実機検証は後回しにする。Phase 2の実装は、WindowsとFX-04の検証を除いて完了した。** LAT-01・02、PART-01〜04、MIDI-01〜06、VIS-01・02、OUT-01〜04、SYNC-01・02、WAV-01〜03、FX-01〜03、EXP-01〜05（動画はmacOS）を実装済み。MIDI-07のUSB鍵盤2台での確認は未実施。LAT-03・04は[事前確認と負荷テストの記録](latency-measurement.md)を基に、USB鍵盤と有線出力の実機検証を続ける。LAT-05はWindowsでの作業が残る。

[独立した複数のキーボードを使う場合](prd.md#keyboards)は、次の順で動作確認する。

| 段階 | 対象 | 確認すること |
|---|---|---|
| 1. 接続 | PART-01、MIDI-01・06 | 異なるポートを同時に選択し、それぞれに入力表示が出る |
| 2. 独立性 | PART-02〜04、MIDI-02 | 同じCh.1の同じ音を弾く。片方の離鍵、ペダル、抜線がもう片方に影響しない |
| 3. 記録 | MIDI-03〜05・07 | 通常録音と直近2分の両方で各演奏を別トラックに保存し、機器なしで再生できる |
| 4. 表現と出力 | VIS、OUT、SYNC、WAV、FX | 色・記号、音源とエフェクトを個別に設定し、個別WAVには対象の鍵盤の音だけが入る |

作業を開発順に並べた。各項目の後半が完了条件。「検証」は実機や出力ファイルで確認する作業を示す。完了時はチェックを入れ、テスト名または検証記録へのリンクを残す。P0は演奏と記録の基盤、P1は表示・配信・本番録音、P2は作品の書き出し。

## 現在使える機能と確認範囲

Part別のMIDI保存・再読込までの確認範囲を示す。今後の変更でも次の操作を回帰テストに含める。

| 利用場面 | 現在の確認範囲 | 残る確認・開発 |
|---|---|---|
| UC-2 単体録音 | Macの仮想CoreMIDI入力で2チャンネルの打鍵・離鍵・CC64を送り、通常録音と直近2分の両方を保存。再読込で6イベントが一致し、内蔵音源の出力を確認 | USB実機の遅延、WAVを含む長時間負荷 |
| UC-5 独立した複数のMIDIキーボード | [同名の仮想CoreMIDI入力2つ](../crates/msk-midi/tests/virtual_inputs.rs)で同音とペダルの入力元を識別。アプリで仮想鍵盤2台＋ペダル1台の同時接続を確認。鍵域分割とペダル指定を含む[入出力テスト](../crates/msk-audio/tests/part_routing.rs)で通常・直近保存を再読込。非表示・ミュートのPartだけを録音する[選択テスト](../crates/msk-audio/tests/part_mix.rs)と[16入力の発音中にゲインを変えるテスト](../crates/msk-audio/tests/rt_no_alloc.rs)も実施。[別トラック保存と再生](../crates/msk-audio/tests/part_file.rs)で打鍵差・CC88・別体ペダルを確認 | 独立したUSB実機での演奏・抜線・再接続 |
| UC-3 再生 | SMF Format 0/1、速度・シーク・ループ、[再生Part一覧](../crates/msk-ui/src/control_view/song_parts.rs)、Part別の表示切替と色・記号の個別指定 | Part別の音源の選択 |
| UC-4 作品出力 | MIDI保存と再生。[WAVの書き出し](../crates/msk-audio/tests/export.rs)で、通常再生との一致、遅延補正、末尾の残響を確認。[音声付き動画](../crates/msk-ui/src/movie/tests.rs)で、音の一致、絵の時刻、曲末を完成ファイルから確認（macOS） | 大容量音源の等速書き出し、投稿サイトでの再生、Windowsの動画 |
| UC-1 View・配信 | Focus、ViewOnly、[Macの遮蔽・透過試験](wave4-validation.md)。内蔵ピアノのMonitorとAnalog Lab Vの内部MasterをライブMIDI・SMFの両方でメモリ内検証 | 仮想ケーブルまたはループバック機器を使ったOBS収録と同期検証 |

## Phase 1 · P0

<a id="lat"></a>

### LAT — 演奏の遅延と安定性（UC-1・2・5）

設計書 [第5節](architecture.md#sec-5)・[第11節](architecture.md#sec-11)。基準は内蔵音源、外部FXなし、ViewOnlyなし。処理時間、推定遅延、実際に聴こえるまでの時間を別々に記録する。

- [x] **LAT-01** 計測手順と記録用のテストを用意する。既知のMIDI入力時刻とアナログ出力の立ち上がりを同一の時間軸で比較できる。波形の判定方法と試行回数も残す。 [手順と検証記録](latency-measurement.md)・[合成波形テスト](../tools/test_measure_latency.py)
- [x] **LAT-02** 音声設定に要求・実測バッファ、ドライバ遅延、音源・FXの申告遅延、処理の締切超過と入力欠落の件数を表示する。取得できない項目は不明と示す。 [設定画面とテスト](../crates/msk-ui/src/control_view/audio_panel.rs)・[カウンターのテスト](../crates/msk-audio/src/telemetry.rs)
- [ ] **LAT-03** 実機検証。MacのUSB鍵盤と有線出力で、48 kHzの64・128・256サンプルを機器が許す範囲で比較する。中央値、95パーセンタイル、最大値、音切れと5 ms／10 msの目標との差を残す。
- [ ] **LAT-04** 負荷検証。同じ条件で演奏のみ、長時間MIDI録音、直近2分の保存、ViewOnly併用を比較する。音声処理中の割り当てと待機を検出し、録音・描画に起因する遅延増加や欠落を解消する。
- [ ] **LAT-05** WindowsのWASAPI・ASIO出力と遅延取得を整備する。実機ごとに利用可能な設定とLAT-03の結果を残す。

<a id="part"></a>

### PART — 演奏単位と入力割り当て（全UC）

設計書 [第4.1節](architecture.md#sec-4-1)・[第10節](architecture.md#sec-10)。キーボード1台で起動したときの操作を増やさない。

- [x] **PART-01** 永続Part ID、名前、入力条件、送り先、表示、録音対象を定義する。既定で有効なキーボード1台につき1 Partを割り当て、並べ替えてもIDと設定の対応を保つ。 [Partの定義と並べ替え・再接続テスト](../crates/msk-core/src/part.rs)
- [x] **PART-02** 機器・チャンネル・鍵域の割り当てとペダルの送信先を編集できるようにする。独立した鍵盤A・B・Cを割り当てられる。鍵域分割や別体USBペダルも追加設定できる。 [編集画面とテスト](../crates/msk-ui/src/control_view/inputs.rs)・[ルーティングテスト](../crates/msk-core/src/routing.rs)
- [x] **PART-03** Partの追加・削除・名称変更、内蔵ピアノの音量・パン・ミュート・ソロ、表示、MIDI録音対象を実装。非表示やミュートでも録音対象のPartは通常録音と直近保存に残る。 [Parts画面](../crates/msk-ui/src/control_view/mixer.rs)・[2入力の録音・再読込テスト](../crates/msk-audio/tests/part_mix.rs)・[途中切替とWALのテスト](../crates/msk-midi/src/recording.rs)
- [x] **PART-04** 適用した入力割り当てとPart設定を保存・復元する。接続順が変わっても機器IDで照合し、不在時は保持する。代替機には手動で移せる。 [保存と異常系テスト](../crates/msk-ui/src/input_preferences.rs)・[復元と同名機器のテスト](../crates/msk-ui/src/controller/input_session.rs)・[再割り当てテスト](../crates/msk-ui/src/control_view/reassign.rs)

Macでの確認では一時設定を使い、同名の仮想鍵盤2台と別体ペダルを割り当てて再起動した。1台を別IDの同名機器に置き換えた段階では元の設定ファイルが変わらず、明示的に移した後の再起動でPart名・音量・パン・録音対象が復元された。全機器が不在の状態で起動してから逆順に接続した場合も、3入力が開くことをログで確認した。操作窓は非表示扱いだったため、再表示直後の描画は未確認。

<a id="midi"></a>

### MIDI — 同時入力とマルチトラック録音（UC-2・3・5）

ライブ入力の上限は16入力・16 Part。1 Partで別体ペダルがなければ受信チャンネルを保つ。複数Partまたは別体ペダル使用時は、入力チャンネルの絞り込み後にPart番号を出力チャンネルとして使用する。既定では音源を共有する。イベントのあるPartが1つならFormat 0、複数ならFormat 1で保存する。ライブ入力の設定は次の起動時に復元する。

設計書 [第4.1節](architecture.md#sec-4-1)・[第8.1節](architecture.md#sec-8-1)。PART-01のIDを入力からファイルの再読込まで引き継ぐ。

- [x] **MIDI-01** 独立したMIDIキーボードの各入力を同時に開き、音声・記録・描画へ独立配信する。2台が同じCh.1、同じ音高を送っても、一方の離鍵で他方を止めない。 [同音の統合テスト](../crates/msk-audio/tests/part_routing.rs)・[切断・受信順テスト](../crates/msk-audio/src/engine.rs)
- [x] **MIDI-02** 入力元別に押鍵、CC64・66・67・88、ピッチベンドを保持する。[同音で抜線・再接続・経路変更を模擬](../crates/msk-audio/tests/part_routing.rs)し、もう一方の内蔵ピアノの出音を単独演奏とサンプル単位で比較。通常録音・直近保存も再読込した。[音声](../crates/msk-audio/src/engine.rs)・[録音とWAL](../crates/msk-midi/src/recording.rs)・[描画](../crates/msk-scene/src/delay_queue.rs)のキューあふれを個別に再現し、[音声復旧時のメモリ確保・解放がゼロ](../crates/msk-audio/tests/rt_no_alloc.rs)であることを確認。USB鍵盤2台での検証はMIDI-07に残す。
- [x] **MIDI-03** 通常録音・直近2分・無音区切り保存で共通の起点からPart別の名前付きトラックを作る。[保存・再読込テスト](../crates/msk-audio/tests/part_file.rs)でFormat 1の時間差・ペダル・14 bitベロシティと、1 PartのFormat 0で複数チャンネルを維持することを確認。[負荷テスト](../crates/msk-audio/tests/rt_no_alloc/live_load.rs)で描画停止中も通常録音1,600音と直近保存1,200音が正しいトラックに入ることを確認。
- [x] **MIDI-04** 直近2分・無音区切り保存とWAL復旧で、受信順から各イベントのPartを特定する。[履歴の上書きと切り出し境界](../crates/msk-midi/src/recording/tracks.rs)、[同時刻の割り当て変更・プロセス終了後の名前付きトラック復旧](../crates/msk-midi/tests/part_recovery.rs)、[破損した末尾と旧形式の復旧](../crates/msk-midi/src/wal.rs)、[復旧処理中の新規録音](../crates/msk-midi/src/recording/export.rs)を検証。
- [x] **MIDI-05** [再生Part](../crates/msk-midi/src/playback_parts.rs)をFormat 0ではチャンネル別、Format 1では演奏トラック別に作成。[録音元の照合](../crates/msk-audio/tests/part_file.rs)、[同一チャンネル・テンポ専用トラック・ペダル中のシークとループ](../crates/msk-audio/tests/playback_parts.rs)、[トラック別CC88](../crates/msk-audio/src/scheduler.rs)、[両画面の色・記号](../crates/msk-ui/src/visualizer.rs)を検証。
- [x] **MIDI-06** MIDI inputを機器ごとの選択式にする。接続中の各機器を個別に有効化・無効化でき、同一機種2台でも打鍵に反応する表示で識別できる。 [設定画面](../crates/msk-ui/src/control_view/inputs.rs)・[接続管理](../crates/msk-ui/src/controller/inputs.rs)
- [ ] **MIDI-07** 実機検証。独立したUSBキーボード2台をCh.1のまま接続し、両方で中央ドを押す。Aのペダル操作、離鍵、抜線、再接続中もBの発音と録音が続く。両方を外して保存したMIDIを開き、演奏が別トラックで再現される。1台のチャンネル分割や仮想ポートだけで検証済みにしない。

## Phase 1 · P1

<a id="vis"></a>

### VIS — パート表示（UC-1・3・4・5）

設計書 [第7.2節](architecture.md#sec-7-2)。PART-01とMIDI-05の対応を利用する。

- [x] **VIS-01** ライブ入力と再生ファイルの各Partに[色・記号の設定画面](../crates/msk-ui/src/control_view/part_style.rs)を追加。色と記号を別々に自動設定に戻せる。[テーマ切替と同色の異なる記号](../crates/msk-scene/src/strings.rs)、[ライブ設定の保存・再読込と録音元の照合](../crates/msk-ui/src/controller/appearance.rs)、[両画面の一致](../crates/msk-ui/src/visualizer.rs)をテスト。再生Partの表示変更は曲を開いている間だけ有効とする。
- [x] **VIS-02** 「光の弦」で同音を弾くPartごとに[弦と鍵盤際の光を分離](../crates/msk-scene/src/strings/lanes.rs)。[打鍵・離鍵・連打・強弱・CC11・ペダルの余韻・黒鍵の16パート同時押し](../crates/msk-scene/src/strings.rs)、[PC鍵盤と外部鍵盤のペダル履歴](../crates/msk-scene/src/delay_queue.rs)、[再生とライブが重なるときの両画面の投影](../crates/msk-ui/src/visualizer.rs)を自動テストで確認。

<a id="out"></a>

### OUT — 奏者用Monitorと配信用Master（UC-1・2・5）

設計書 [第4節](architecture.md#sec-4)・[第5節](architecture.md#sec-5)。初回は1 Partで内蔵ピアノと既存VST3音源を別々に鳴らし、その後、複数のPartへ広げる。

- [x] **OUT-01** [Sound → Monitor](../crates/msk-ui/src/control_view/sound.rs)からDirectとLow latencyを切り替える。既定では全Partで1音源を共有する。通常時の1回描画、分離時のVST3相当の処理停止・復帰、4096サンプルの遅延、緊急消音を[自動テスト](../crates/msk-audio/tests/monitor.rs)で確認。[切替中の音声コールバック内のメモリ確保・解放ゼロ](../crates/msk-audio/tests/rt_no_alloc.rs)も確認。Macの[メモリ内検証](../crates/msk-ui/examples/vst3_render.rs)ではAnalog Lab Vと内蔵ピアノの分離でライブMIDI・SMFとも欠落0。USB鍵盤からアナログ出力までの実測はLAT-03で行う。
- [x] **OUT-02** [Broadcast → Audio routing](../crates/msk-ui/src/control_view/audio_panel/routing.rs)で同一サンプルレートの別機器を選び、Masterだけを送る。出力別の音量・ミュート・メーター・試聴を実装。[自動テスト](../crates/msk-audio/src/broadcast/tests.rs)で両経路の分離、バッファ長の違い、消音とキュー不足を確認。Macでは同じ内蔵機器で2本の無音ストリームを検証。実際の別機器・Windowsでの確認と[OBS収録](../README.md#send-master-audio-to-obs)は未実施。
- [x] **OUT-03** [配信機器の接続処理](../crates/msk-audio/src/broadcast/connection.rs)を音声・UIから分離。過負荷時は古い音声を破棄して自動復帰し、切断時は[Retry Master](../crates/msk-ui/src/control_view/audio_panel/routing.rs)で同じ機器に再接続する。[負荷試験](../crates/msk-audio/tests/monitor.rs)で分離時の内蔵音と基準音がサンプル単位で一致し、通常・直近のMIDIが全件残ることを確認。[出力停止・再接続・キャンセル試験](../crates/msk-audio/src/broadcast/tests.rs)ではMacの無音ストリームで障害を模擬。別機器の物理抜線とOBSでの復帰確認は未実施。
- [x] **OUT-04** [Parts → Instrument](../README.md#give-each-part-its-own-instrument)で共通VST3＋FXとPart専用の内蔵ピアノを併用し、[Master側](../crates/msk-audio/src/monitor/parts.rs)で遅延差を補正する。[2入力の回帰テスト](../crates/msk-audio/tests/master_pdc.rs)で720・144サンプルの同時打鍵、FXバイパス後の逆転、Monitorとの分離と緊急消音を確認。Macの[メモリ内検証](../crates/msk-ui/examples/vst3_render.rs)ではAnalog Lab Vの48サンプルと検証用FXの4,096サンプルを合わせ、48 kHzでMasterは86.33 ms、Monitorに追加した補正は0サンプル。ライブMIDI・SMFとも欠落0。実機の出音とOBS録画はSYNC-03、複数の異なる外部音源の割り当てはFX-01で追加した。

<a id="sync"></a>

### SYNC — 手元と視聴者の映像同期（UC-1・3）

設計書 [第5節](architecture.md#sec-5)・[第7節](architecture.md#sec-7)。OUT-01の出力時刻を用い、配信の確認にはOUT-02を使う。

- [x] **SYNC-01** 手元とViewOnlyの読取位置、表示予定時刻、押鍵・ペダル状態を独立させる。OBS補正の変更が手元へ影響せず、ライブとSMFの双方に反映される。 [両画面の時刻・ペダル・補正・曲頭と曲末のテスト](../crates/msk-ui/src/controller/timeline/tests.rs)、[同じ履歴を異なる時刻で投影するテスト](../crates/msk-scene/src/strings.rs)、[Masterの遅延推定のテスト](../crates/msk-audio/src/broadcast/tests.rs)で確認。実機とOBS録画での確認はSYNC-03に残す。
- [x] **SYNC-02** 別出力機器の時計差、動的なプラグイン遅延、シーク・速度変更・ループ・遮蔽からの復帰に追従する。長時間でずれが累積しないことを確認する。 [音声エンジンを動かして両画面を出音中のブロックと照合するテスト](../crates/msk-ui/src/controller/timeline/tests.rs)で、シーク・ループ・速度変更・停止中も差は2 ms未満。[時計差の模擬試験](../crates/msk-audio/src/broadcast/tests.rs)では±300 ppm・10分で音切れ0。OBS補正は[ViewOnlyの設定](../crates/msk-ui/src/capture.rs)として次回起動時に復元する。別々の実機2台とスリープ復帰の確認はSYNC-03に残す。
- [ ] **SYNC-03** 実機検証。Masterに4096サンプルの遅延を与え、手元の遅延をLAT-03と比較する。OBS録画の冒頭・途中・末尾で出音と鍵盤が±1フレーム以内に収まり、操作UIやMonitor音が入らないことを確認する。
- [ ] **SYNC-04** Mac／Windowsで透過・クロマキー、複数モニター、プラグイン画面を重ねた状態の連続キャプチャを確認し、環境ごとの制限を残す。

## Phase 2 · P1

<a id="wav"></a>

### WAV — ライブ録音（UC-2・5）

設計書 [第8.2節](architecture.md#sec-8-2)。まずOUT-01のMasterを録音し、OUT-04の補正を個別WAVに適用する。

- [x] **WAV-01** MIDIのみ、WAVのみ、両方を選べるようにする。MasterのFX後を24 bit PCMまたは32 bit floatで保存し、Monitor専用音を含めない。[録音テスト](../crates/msk-audio/tests/master_recording.rs)でDirectとLow latencyの両方について、FXの遅延補正、MIDIと共通の起点、停止直前の音、内蔵ピアノの除外を確認。過負荷、出力停止、保存先の異常では完成ファイルを作らない。Macの内蔵出力で10秒の無音録音と、アプリからの録音・停止・録音中の終了を確認。外部音源と長時間録音は未確認。
- [x] **WAV-02** Part別WAVの出力を追加する。個別FX後と全体ミックスを同じ起点・長さで保存し、遅れて入ったPartの無音と音源遅延を確認する。[3入力のテスト](../crates/msk-audio/tests/master_recording.rs)で703・61・0サンプルの経路の打鍵位置、遅れて入るPart、停止直前の同時打鍵、全ファイルの和とMasterの一致を確認。分離できるのは専用の音源を持つPartで、DirectとLow latencyの両方に対応する。音源を共有するPart、PC鍵盤、再生曲は1つのファイルにまとまる。
- [x] **WAV-03** バックグラウンド書き込み、ヘッダの定期更新、4 GiBを超える録音と復旧を実装する。ディスク満杯・強制終了・書き込み遅延でも不完全な出力を明示し、復旧可否を[障害ごとの表](architecture.md#wav-recovery)に記録する。[録音テスト](../crates/msk-audio/tests/master_recording.rs)で、録音中のプロセスを強制終了したファイルの復旧と打鍵位置、録音中のファイルを触らないこと、小さなディスクを満杯にしたときの保存を確認。4 GiB超は疎ファイルで確認し、同じヘッダのファイルを`afinfo`と`ffprobe`で読めた。アプリの起動時の復旧と通知も確認。実際の数時間の録音と電源断は未確認。

<a id="fx"></a>

### FX — 音源と後段エフェクト（UC-1・2・3・4・5）

設計書 [第4.2節](architecture.md#sec-4-2)・[第6節](architecture.md#sec-6)。Partと出力先を明示し、音源が1つのときの操作を残す。

- [x] **FX-01** [Parts → Instrument](../README.md#give-each-part-its-own-instrument)でPartごとに内蔵音源、VST3、macOSのAU音源を選べるようにする。別Partの設定変更で既存音源を再ロードしない。Directでは実際の音源を奏者にそのまま返し、Masterだけ遅延をそろえる。Low latencyでは同じ音源をMaster側へ移し、手元は内蔵ピアノにする。[音源のテスト](../crates/msk-audio/tests/part_instruments.rs)で即時応答、整列、並び替え・切り替え時の再ロードなし、押鍵中の変更を確認。[実音源の負荷](latency-measurement.md#part-instruments)では、Analog Lab VとAU、内蔵ピアノの併用でDirectの締切超過0。Analog Lab V 3つはDirectでは間に合わず、Low latencyでは手元・Masterとも欠落0。過負荷は画面に表示する。UVI Workstationと物理鍵盤2台は未確認。
- [x] **FX-02** [Effects](../README.md#add-vst3-effects)で、共通の音源と専用音源を持つPartのそれぞれにVST3エフェクトを追加し、並べ替え、バイパス、削除できるようにする。音源は再ロードしない。[録音のテスト](../crates/msk-audio/tests/master_recording.rs)でピアノ→EQ→リバーブの結果がMasterとPart別のWAVに残ること、[Partのテスト](../crates/msk-audio/tests/part_instruments.rs)で両方のMonitorでの変更を確認。[FabFilter Pro-Q 4での確認](latency-measurement.md#vst3-effects)では、3つの処理モードでPart別WAVのEQ曲線が一致した。Master全体へのエフェクトは対象外。Windowsと、Pro-Q 4以外の製品は未確認。
- [x] **FX-03** 純正エディタと状態保存・復元を整備する。MacのAU、VST3の各設定を曲とともに開き直し、プラグイン不在時も元の状態を保持する。[音の保存と復元](../README.md#save-and-reopen-your-sound)で、全音源・エフェクトの設定、順番、名前を曲の隣の1ファイルに保存する。[ファイルのテスト](../crates/msk-ui/src/sound_file.rs)、[Partとの照合のテスト](../crates/msk-ui/src/controller/sounds.rs)、[AUの状態のテスト](../crates/msk-plugin/src/au_macos.rs)に加え、[5製品での往復](latency-measurement.md#plugin-state)を確認。アプリでは、サンプルレートの変更、見つからないプラグインを含む再保存、Retryでの復帰、曲を開いたときの読み込みを確認した。AUの純正画面はmacOS付属の音源、Analog Lab V、UVIWorkstationで開閉できた。Windowsでのアプリの動作、UVIWorkstationで音色を読み込んだ状態の復元は未確認。AUv3専用の画面とAUエフェクトは対象外。
- [ ] **FX-04** 実機検証。大容量音源と高遅延FXを使用し、遅延変更の追従、バイパス後の音源遅延、配信と録音の同時負荷を測る。

## Phase 2 · P2

<a id="exp"></a>

### EXP — 再生からのファイル出力（UC-3・4）

設計書 [第9節](architecture.md#sec-9)。VISの設定、WAVの書き込み、FXの再生経路を利用する。

- [x] **EXP-01** 読み込んだMIDIからWAVを生成する。高速と等速を選択でき、先頭の遅延補正と末尾の残響を確認できる。[Export…](../README.md#export-a-song)から保存し、書き出し中も内蔵ピアノで演奏できる。[書き出しのテスト](../crates/msk-audio/tests/export.rs)で通常再生との全サンプル一致（末尾のフェードを除く）、4,801サンプルの遅延補正、15秒の上限、取り消しと失敗時の後始末を確認。[Analog Lab VとPro-Q 4での確認](latency-measurement.md#wav-export)も実施。曲は共通の音源で鳴り、Part専用の音源は使わない。大容量音源の等速書き出しとWindowsは未確認。
- [x] **EXP-02** 再生と共通のPart設定・ノーツ・背景を固定時刻で描画する。1080p／4K・60 fpsでウィンドウサイズや最小化に左右されない。macOSで[ウィンドウを使わずに描く](architecture.md#sec-9)。[テスト](../crates/msk-ui/src/controller/video/tests.rs)で、描く順序によらず同じ絵になること、時刻のずれが積もらないこと、Partの色・記号・表示の反映、曲末の長さを確認。デモ曲の32枚をgpuiの描画と比べ、Barsは最大13画素で1/255の差、Lightning stringsはひし形の縁（全体の0.05%以下）だけが異なった。Apple M2での速度は1080pで約1,140枚/秒、4Kで約490枚/秒。[絵の保存と速度の測定](../crates/msk-ui/examples/video_frames.rs)ができる。Windowsの描画は未実装。
- [x] **EXP-03** 音声付きMOV（H.264＋PCM 24 bit）とMP4（H.264＋AAC）を出力する。冒頭・中間・末尾の同期、最終ノーツ、残響、フェード、フレーム数を生成ファイルで検査する。macOSで[Export…](../README.md#export-a-song)から保存できる。[テスト](../crates/msk-ui/src/movie/tests.rs)で完成ファイルを読み戻し、全フレームの時刻、選んだフレームの絵、WAVとの音の一致、AACの打鍵位置（誤差1 ms以内）、最終ノーツと残響、取り消しと失敗時の後始末を確認。[書き出し中の演奏への影響](latency-measurement.md#video-export)も測定した。Windowsは未実装。
- [x] **EXP-04** 出力設定、進捗、試聴、キャンセル、障害復帰を用意する。配信・録音との競合を開始前に知らせ、失敗後も音源を戻して演奏できる。[試聴のテスト](../crates/msk-audio/tests/export.rs)で、ファイルとMasterに影響しないことを確認。[コールバックのテスト](../crates/msk-audio/tests/rt_no_alloc.rs)でメモリ確保0件。[異常終了後の片付け](../crates/msk-ui/src/export_remains.rs)、ディスク満杯、4K等速の試聴は[実アプリでも確認](latency-measurement.md#export-recovery)。Windowsは未確認。
- [x] **EXP-05** 音名・コード名HUDを追加し、手元、配信、動画で表示対象を選べるようにする。[Display](../README.md#show-note-and-chord-names)と書き出しの設定で、音名とコード名を個別に選べる。[判定のテスト](../crates/msk-scene/src/chord/tests.rs)で、和音名、転回形、異名同音のつづり、指がずれた打鍵・離鍵で途中の名前が出ないことを確認。[動画のテスト](../crates/msk-ui/src/controller/video/tests.rs)で、選んだ動画だけに表示され、描く順序によらないことを確認。[画面と4K動画、描画時間](latency-measurement.md#names)は実アプリで確認した。USB鍵盤での演奏とWindowsは未確認。

<a id="ext"></a>

## 将来拡張

- [ ] **EXT-01** 外部MIDI出力と内部発音のミュートを追加し、送り先ごとに動作確認する。
- [ ] **EXT-02** カスタムSF2の選択とユーザー定義のタッチカーブを追加し、内蔵音源の既定値へ戻せるようにする。
- [ ] **EXT-03** 詳細なテーマ、任意色のクロマキー、表示鍵域、最前面固定、クリック透過、配信フレーム上限を設定可能にする。

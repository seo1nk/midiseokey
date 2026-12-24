# midiseokey

**Ultra-lightweight, studio-grade MIDI player, recorder, plugin host, and OBS piano visualizer built in Rust + `gpui` 0.3.**

This work-in-progress app plays and records MIDI with a built-in piano, VST3 instruments on macOS and Windows, and AudioUnit instruments on macOS. It also includes a SoundFont processor. Plug-ins open their own editors, and [a sound file](#save-and-reopen-your-sound) brings back every instrument, effect and setting with your song.

---

[Product requirements](docs/prd.md) · [Architecture](docs/architecture.md) · [Implementation checklist](docs/implementation.md)

Connect independent keyboards and a separate USB pedal in **MIDI input → Set up inputs…**. Keyboards can both send on channel 1. Recordings keep [named parts on separate MIDI tracks](#record-named-midi-tracks). With a VST3 instrument you can [monitor the built-in piano](#monitor-the-built-in-piano) while rendering a separate internal Master. Send [Master audio to OBS](#send-master-audio-to-obs) through a separate output device. [Export a song](#export-a-song) to WAV, or to a video on macOS.

## Key Features

- **Lock-Free, Zero-Allocation Real-Time Audio Engine (`msk-audio`)**
  - `ScopedDenormalGuard` (`FPCR.FZ` on Apple Silicon / `FTZ + DAZ` on x86_64) prevents denormal CPU spikes.
  - `SubBlockSlicer` splits arbitrary host buffer sizes cleanly into `<= 512`-frame plugin sub-blocks with exact `sample_offset` rebasing.
  - Non-destructive 16-slot `SlotArena`: add, bypass, remove, or reorder FX without disturbing Slot 0 (instrument).
  - **Low-latency bypass** skips high-latency effects while leaving the instrument and built-in reverb active. Instrument latency still counts toward the displayed total.
  - Ships ready-to-play with a built-in sampled **Grand Piano** (`Slot 0`) and **Concert Reverb** (`Slot 1`), plus macOS AudioUnit v2 (`aumu` / `aufx`) hosting & out-of-process quarantine scanning.
- **Asymmetric A/V Sync & Precision MIDI (`msk-core`, `msk-midi`, `msk-scene`)**
  - **Live performance**: zero artificial audio delay (`sample_offset = 0`), while each window reads one shared performance history at its own presentation time. Control follows the Monitor delay. ViewOnly follows the Master delay plus the OBS offset.
  - **SMF playback**: sample-accurate Format 0 / Format 1 playback with variable tempo maps, CA-031 14-bit `CC88` velocity support, `0.25x–2.00x` speed, click-free Seek & A-B Loop via O(log N) **MIDI State Chase**, and a 128-bucket **Note Density Minimap**.
  - **Always-on retrospective MIDI capture with a two-minute save shortcut** (`4.0 MiB` fixed ring buffer) with 5-second silence take splitting and 1-click `960 PPQN` `.mid` export to `midiseokey` in your Music folder.
  - Hardware MIDI feeds audio, recording and drawing through independent SPSC rings. Audio and recording continue while the UI is busy.
  - A recording worker checkpoints a CRC32-protected WAL every second under the OS app data directory (`~/Library/Application Support/midiseokey/recovery/session_<unix_ms>_<pid>.wal` on macOS). On startup, choose **Recover .mid** to export to `midiseokey` in your Music folder or **Discard WAL** to delete that session. Recovery keeps the complete frames up to the first damaged or incomplete frame. Events since the last checkpoint may be missing. Unresolved sessions survive subsequent launches.
- **Piano controls and separate OBS ViewOnly window in `gpui` 0.3 (`msk-ui`)**
  - **Falling & Rising modes** for SMF playback. Live keys always produce rising bars, including when playing over a falling SMF. Pause and Stop hide the SMF layer. Both windows share the performance history and keep independent timing, pedal state and projection buffers.
  - **Anti-flicker Sustain Pedal Ambient** (`PedalSmoother`: `180 ms` attack / `520 ms` release):
    - `Dark` mode: subtle Oklch background gradient shift (`ΔL <= 0.035`).
    - `Transparent` mode: `Alpha = 0` upper playfield + `88 px` localized horizon glow above the 88 keys.
    - `ChromaKey` mode: solid green/blue backdrop with spill-suppressed opaque bars (no outer translucent halo).
  - **Idle rendering** stops advancing the visual timeline when playback, live bars and pedal transitions settle.
  - **Note and chord names** can be shown separately in your own window, in ViewOnly and in exported videos.
  - **ViewOnly output** provides a separate capture window with physical pixel presets, custom dimensions and saved placement. On macOS, a timer drives GPUI when the native display link stops while the window is covered.

---

## Workspace Architecture

```text
midiseokey/
├── docs/
│   ├── prd.md                  # Product requirements and use cases
│   ├── architecture.md         # Architecture and detailed design
│   └── implementation.md       # Remaining features and acceptance checks
├── packaging/                  # Icon, Info.plist, Windows installer script, texts inside the downloads
├── xtask/                      # `cargo xtask dist` builds the downloads
└── crates/
    ├── msk-core/               # Pure domain models (MIDI, CA-031 CC88, TempoMap, VelocityCurve, Oklch, PedalSmoother)
    ├── msk-midi/               # SMF 960 PPQN I/O, MIDI State Chase, Minimap, Demo SMF, Retrospective Buffer, WAL, midir
    ├── msk-plugin/             # RealtimeAudioProcessor, Built-in Piano/Reverb, SF2, Simulated High-PDC FX, macOS AUv2, Quarantine Scanner
    ├── msk-audio/              # Lock-free AudioEngineKernel, SubBlockSlicer, SlotArena, TripleBuffer curves, cpal + CoreAudio latency
    ├── msk-scene/              # 88-key geometry, LiveVisualDelayQueue, Falling/Rising VisualizerProjector
    ├── msk-ui/                 # gpui 0.3 AppController, PianoVisualizerElement, ControlWindowView, ViewOnlyWindowView, macOS guards
    └── midiseokey/             # Desktop binary, `--scan-plugin` quarantine subcommand, `--self-test-headless` E2E smoke test
```

---

## Quick Start

### Download

[Releases](https://github.com/seo1nk/midiseokey/releases) hold an installer and a zip for macOS 13 or later (Apple silicon and Intel) and for 64-bit Windows 10 and 11. The app is not signed by a registered developer, so the first start is blocked:

- **macOS.** Open **System Settings → Privacy & Security** and click **Open Anyway**, for the installer and again for the app if asked.
- **Windows.** Click **More info → Run anyway**. The Windows version is new and has had little testing on real computers. Video export is available on macOS only.

For a newer state than the last release, [build the app yourself](#build-the-downloads).

### Build & Launch GUI

```bash
# Launch with the built-in expressive piano demo ("Nocturne in F")
cargo run --release

# Launch and immediately load an external Standard MIDI File (.mid)
cargo run --release -- path/to/performance.mid
```

### Play the built-in Grand Piano

The bundled [7.6 MiB SoundFont](assets/README.md) uses 90 recordings from Alexander Holm’s Salamander Grand Piano v3. The player selects a soft, medium or strong recording and uses continuous velocity for level and brightness. It supports 64 voices, a continuous damper pedal (CC64), sostenuto (CC66) and soft pedal (CC67). Lifting the damper pedal all the way ends the notes of released keys, even if it goes down again at once, as in many MIDI files. Playback works offline.

The app starts on **Sound** with the built-in Grand Piano. Drag **Piano volume** and **Reverb** to adjust their levels. Reverb starts at a light 10%. Switch it off without losing the mix setting. **Touch response** changes how key velocity affects the sound. Use **Save** under **Sound file** to [keep them](#save-and-reopen-your-sound).

- In **MIDI input**, use **Set up inputs…** for keyboards and pedals. **Show keys** labels the playable computer keys while playback is stopped. Focus mode and ViewOnly omit the labels.
- In **Display**, choose a theme, color notes by velocity, part, track or channel, and adjust the visual response. **Song offset** shifts file playback in both windows.
- Use **−** and **+** beside **Speed** to step through playback rates. Click the rate to restore 1×. **Set A** and **Set B** mark a practice section. Setting B starts the loop.
- **Record** starts a full take. **Stop recording** saves it to `midiseokey` in your Music folder.
- The label beside **Record** shows what is captured. Click it to choose **MIDI**, **WAV** or **MIDI + WAV**, and 24-bit PCM or 32-bit float. MIDI is the default and the choice is remembered.
- WAV contains the Master mix after effects, including a playing song. Output faders, test tones and the piano heard through Low latency monitoring are left out. Files recorded together share a name and starting point.
- **Files → Master + parts** also writes each separate Master sound to its own file: every part with [its own instrument](#give-each-part-its-own-instrument), and one `_shared` file for everything on the instrument in **Sound**. All files start and end on the same sample and add up to the Master mix. If no part has its own instrument, only Master is saved.
- If audio is lost or the disk fails, the WAV is kept as `*.incomplete.wav` with a message. MIDI recording continues.
- After a crash or power cut, the next launch repairs the unfinished WAV and saves it as `*.recovered.wav`. Usually no more than the last few seconds are missing. If a file cannot be repaired, it stays as `*.wav.part` and the app says why.
- Recordings over 4 GB, about 4 hours in 24-bit at 48 kHz, are saved as RF64 with the same `.wav` extension. Most audio software opens them, but some older players do not.

### Record named MIDI tracks

1. In **MIDI input → Set up inputs…**, use **Rename** to label each part. Check **MIDI rec** in **Parts**. A separate pedal follows its selected destinations.
2. Press **Record**, play, then press **Stop recording**. The file preserves the rests from Record to the first note, between parts and up to Stop. If you keep playing, Stop closes held keys and pedals in the saved copy only.
3. Open the saved `.mid` and choose **Display → Color by → Track** to follow each part. You can play the file with the original keyboards disconnected.

Live MIDI saves use 960 PPQN. One part with events produces a named Format 0 track. Multiple parts produce a Format 1 file with a tempo track followed by the named performance tracks in setup order. Parts without events are skipped. Computer keys get their own track and use a free MIDI channel when available. With all 16 channels occupied, they share channel 1 on playback.

### Save the last two minutes

Click **Save last 2 min** in Control or Focus, or press **⌘S** on Mac or **Ctrl+S** on Windows. The shortcut also works when ViewOnly has keyboard focus. Confirmation stays in Control or Focus so it does not appear in OBS.

- The file contains live MIDI and computer keyboard input from the 120 seconds before the request. Pauses between phrases are preserved. The clip starts at the first event, with any notes held across the cut restored at its start. Held keys and pedals are released at the end of the clip.
- Each save creates a new `last_2min_*.mid` in `midiseokey` in your Music folder. Saving a clip leaves a running **Record** session untouched. Playback of a loaded song and audio output are excluded. No file is created if the window contains no live notes.
- **MIDI input → Save last take** still selects the most recent take using a five-second silence gap.
- The live history holds 262,144 events (4 MiB). If an unusually dense stream fills it in under two minutes, the app warns that only part of the window was saved. The full recording uses separate storage.

### Read light strings

**Display → Light strings** is the default for both the control window and ViewOnly. A filled point marks the strike and a hollow point marks physical release. A thin core stays visible throughout the hold. The changing width and brightness show the visual envelope, including MIDI expression (CC11). When a key repeats quickly, the string before stops short of the new strike and leaves out its hollow point, so that every strike stands out. The keyboard edge glows separately for up to three seconds after release. **Bars** draws solid blocks instead. The harder the strike, the wider and brighter the bar. The hardest fills the key.

- Choose **Color by → Part** to follow the order in **Parts**, **Track** for original track numbers, or **Channel** to distinguish channels within one track.
- When a part strikes a key that another part still holds, its string takes a lane beside it. A string never changes its width on the way. Look at the keyboard edge to see who is still holding the key. A bright marker means a physical press. A fading patch of color without a marker is a released note. Sustain can prolong the glow without stretching the string.
- Under **Envelope**, use the arrows to select **All channels** or one MIDI channel. **Piano** uses the built-in piano's register-dependent decay and continuous damper pedal (CC64). **Organ** holds, **Strings** swells and **Bass** decays quickly.
- These settings affect the visualization for the current session. They do not switch instruments or measure the audio output. The same channel on two tracks uses the same response. File playback, connected MIDI inputs and the computer keyboard use separate pedal and expression histories.

### Show note and chord names

The names of the keys you hold, such as `C4`, and of the chord they form, such as `Fm9/C`, can appear in the top left corner. They are off until you turn them on, and each picture has its own setting:

| Picture | Setting |
| --- | --- |
| Your own window | **Display → Names here** |
| ViewOnly, for OBS | **Display → In ViewOnly** |
| An exported video | **Export… → Names in the video** |

- Note names appear with the key. In a song, the chord name changes with the bass, because the app knows which notes will join it. When you play, it follows once the same notes have sounded for 1/20 second, so that a chord never flashes up in parts. It stays half a second after they end.
- A chord counts the keys you hold and the notes that the sustain pedal keeps, for up to 10 seconds after you release a key. A broken chord therefore gets its name with the pedal, and can grow from `Dm` to `Dm9` as you add notes. Until there are enough, `D…` shows the new bass. Lifting the pedal starts over.
- If a melody over the pedal does not fit into a common chord, the name counts the notes from the lowest up and leaves out those above. Fewer than three different notes have no name, and neither have keys without a common chord name that you hold without the pedal.
- The lowest note is the bass. The same keys can have several names, and the app does not know the key of the music: C, E, G and A are `C6` above C and `Am7` above A.
- Any MIDI file works. A broken chord needs the pedal or a held bass in the file. Drums on channel 10 are ignored.
- Songs and live playing are named together. Hidden parts are left out. Middle C is `C4`.

### Set a part’s color and marker

Open **Parts → Live inputs** or **Parts → MIDI file** and choose **Style** on a row. The swatch previews its color and marker. Both the control window and ViewOnly update as you play.

- **Color** offers eight swatches. Click **Custom…** or the current hex value, type six hex digits or paste a value such as `#38BDF8`, then press **Enter** or click **Apply**. Press **Esc** to cancel entry. The display adjusts brightness with velocity, including for very dark and very light colors.
- **Marker** offers **Round**, **Square** and **Diamond** for light strings. A filled marker shows the strike and a hollow one shows the release. Choose **Light strings** to see markers if you use **Bars**.
- Each **Auto** button restores that setting alone to the current **Display → Color by** mode. Manual choices survive theme changes.

Live styles are saved with input settings. When you open a recording that identifies a configured live part, it starts with that part’s current style. Other files start on Auto. Changing a file’s style affects only the open song and leaves live settings and MIDI data unchanged. File-specific edits reset when you open a file again.

### Play multiple keyboards and assign pedals

Connect the keyboards and play a key on each one. The app adds every keyboard you play as its own part, with its own MIDI track, and remembers it. The first note sounds and records like any other, only a few hundredths of a second late. Do this before you press **Record**: keyboards are not added during a recording.

To choose the devices yourself, split a keyboard or assign pedals:

1. Open **MIDI input → Set up inputs…**. New devices appear within a second. While the panel is open, playing adds nothing.
2. Select **Keyboard** for each independent keyboard, including ones that transmit on the same channel. **Apply** connects the selected inputs. Reopen the panel and play a key to identify matching device names by the **Playing** indicator.
3. Set **Channel** to **All** or 1–16. **Low** and **High** include both endpoints. Click a note, type 0–127 and press Enter. **Split** divides a range at middle C (60) when possible. The numbered keyboard buttons reassign a part to a device.
4. Choose **Pedal only** for a separate pedal controller. Under **Pedal to**, select one or more parts. Each part has one pedal source for sustain, sostenuto and soft pedal. Choosing a new source replaces the previous one.
5. Choose **Apply** between takes. Changed routes release held keys and pedals and center the pitch bend. **Cancel** discards edits. **Off** removes a device's assignments, and playing it does not add it again until you choose **Keyboard**. Applying with all devices off keeps hardware input disabled on the next launch.

Ports for a keyboard's buttons and faders, such as **MCU/HUI** or **DAW**, and cables between apps, such as **IAC** or **loopMIDI**, are never added by playing. Choose them in the panel if you need them.

### Remembered inputs

The app saves applied assignments and changes made in **Parts** to `midiseokey/midi-inputs.json` under the OS configuration directory. This includes part names, splits, layers, pedal destinations, monitor settings, visibility and MIDI recording choices. Simply opening the app leaves the file untouched.

- Unplugging one keyboard releases its held notes and pedals and centers its pitch bend. Other parts keep playing and recording. A separate pedal affects the parts selected under **Pedal to**.
- If the app cannot open a device, for example because a DAW on Windows is using it, the status line says so. The app tries again every few seconds.
- A device with the same unique OS endpoint ID resumes automatically, even if the order changes or you plug it in after launch. A matching name alone never reconnects it.
- For a replacement keyboard or pedal, go to **Offline devices**, choose **Move to** for an unused input and click **Apply**. All of the old device's parts move together. **Cancel** keeps the previous setup. **Remove** deletes the offline assignment when applied.
- An unreadable or unsupported settings file stays intact. The app shows a warning and accepts temporary assignments. To start over, quit, move the file aside and reopen the app.

The live input limit is 16 inputs and 16 parts. A single part without a separate pedal keeps the incoming channels. With multiple parts or a separate pedal, the part number becomes the channel for audio, visuals and MIDI recording. All input channels assigned to one part share its channel. By default, all parts share the selected instrument. You can also [give each part its own](#give-each-part-its-own-instrument). The built-in piano separates channels and keeps hardware keys, pedals and bends independent of computer keys and file playback. External instruments may merge them. Regular recordings, **Save last 2 min** and **Save last take** use the same track layout. New recovery files preserve part names and assignments even if you change inputs during a session. Older recovery files open as a single track. When different parts used the same channel at different times, export gives them separate channels if available. With all 16 channels in use, tracks can share a channel.

### Mix live parts during a take

Open **Parts → Live inputs** below the keyboard. Each row uses the same number and name as **Set up inputs…**. In setup, **Rename** edits a name, **Add layer** copies the current range and pedal source, and **Remove** deletes a part. Apply these changes between takes. A layer initially doubles the sound because it shares the original instrument.

| Control | What changes immediately |
|---|---|
| Monitor | **Mute** silences the part. **Solo** keeps one or more parts audible. Mute takes priority. |
| Volume and Pan | Drag a slider to adjust the part. Click its value to restore 100% volume or center pan. |
| Instrument | Shown with two or more parts. Click to [choose a sound for that part](#give-each-part-its-own-instrument). |
| Style | Choose a note color and light string marker independently. |
| Display | **Shown** or **Hidden** controls keys and bars in both the main window and ViewOnly. |
| MIDI rec | **Armed** includes incoming notes and pedals in regular recording and the recent buffer. **Off** ends held notes and pedals in the recording. Previously captured events remain available. |

These levels apply to hardware inputs. Song playback and computer keys keep their own volume. In **Direct**, they work for parts on the built-in piano and for parts with their own instrument, and Master follows them. Parts that share a VST3 or Audio Unit cannot be mixed separately. In **Low latency**, they affect only the piano you hear. Display and MIDI recording stay independent, so you can mute and hide a part while recording it.

### Choose an audio output

Open **Audio settings…** above the sound controls. Select a device, stream sample rate and buffer size, then choose **Apply**. **Refresh** rescans the connected devices. **Back** or **Esc** closes the panel without applying pending edits.

- Smaller buffers reduce latency. Increase the size if playback crackles, or choose **Auto** to let the driver decide. The measured callback size may differ from the requested size when the OS converts sample rates.
- The top panel shows the active output. **Estimated output** adds the measured buffer, driver latency and active instrument and effect delays. It shows **Unknown** until the first callback or if driver latency is unavailable. A bypassed FX delay is listed separately and excluded from the estimate.
- **Late callbacks** counts blocks that took longer to render than the duration of their audio. **Dropped MIDI events** counts losses on the audio path. Check the change in these session counters while playing. See the [measurement procedure](docs/latency-measurement.md) for timing from MIDI input to analog output.
- Switching at the same rate keeps the instrument, editor, effects, MIDI connection and playback position. Disable the Master output and return to **Direct** before changing the sample rate. A rate change pauses the song and reopens every plug-in with its current settings, which can take a while for large sample libraries. With plug-ins loaded, the button reads **Apply & reopen plug-ins**.
- The app remembers applied output settings in `midiseokey/audio-output.json` under the OS configuration directory. If the saved output is unavailable at launch, the app tries the system default. Instruments and effects are kept in [sound files](#save-and-reopen-your-sound) instead.

### Open a MIDI file while the app is running

Click **Open MIDI…** in the control window, press **⌘O** on macOS or **Ctrl+O** on Windows, or drop one `.mid` or `.midi` file onto the control window. You can reopen saved takes from `midiseokey` in your Music folder. The player supports Standard MIDI File formats 0 and 1 with metrical timing.

Some score programs export accents with almost no strength, so the strongest beats go missing. The app raises such notes to the level around them and tells you how many. The file itself stays unchanged, and recordings made with the app play as they are. The current song keeps playing while the new file loads. Once ready, the new song starts at 0:00 with playback stopped and the A–B loop cleared. Press **Space** to play. Cancelling the picker or encountering a load error leaves the current song and loop intact. **Load demo song** returns to the built-in demo.

### Follow individual parts during playback

Open **Parts → MIDI file** to see each part's name, track and channels. Format 0 files have one part per channel that plays notes. Format 1 files have one part per track that plays notes. Tempo and controller tracks still affect playback.

- Choose **Color by part** for automatic colors and markers, or **Style** for individual choices. **Display → Color by** also offers velocity, track and channel modes. A song with several parts, such as the right and left hand of a piano, starts with a color and marker for each part until you choose a mode. A song with one part starts with velocity.
- Click **Shown** or **Hidden** to change what appears in Control and ViewOnly. The music and live recording continue unchanged. **Show all** restores the full display. Opening a file resets its visibility choices.
- **Shared channel** means that parts have at least one MIDI channel in common. Pedals and other channel controls still reach every part on that channel.

New recordings include a stable reference derived from each live part ID in MIDI sequencer metadata. It can link the same part across recordings. The reference omits the raw device ID. Track names remain readable. Files without this metadata use their track and channel numbers.

### Export a song

Turn the open MIDI file into an audio file, or into a finished video on macOS, without playing it through your speakers.

1. Choose the instrument and effects in **Sound**.
2. Click **Export…** below the song title.
3. Choose the file and its quality.
   - **WAV** is sound only, in 24-bit PCM or 32-bit float.
   - **MOV** is a video with uncompressed 24-bit sound, for YouTube and editing.
   - **MP4** is a video with AAC sound, for social media.
   - Videos are 1080p or 4K at 60 fps.
4. Choose a speed. **Fast** finishes sooner. **Real time** takes as long as the song and is safer for instruments that stream large sample libraries. It is preselected when the shared sound uses plug-ins. With **Real time** you can turn on **Listen** to hear the export.
5. Click **Export WAV…**, **Export MOV…** or **Export MP4…** and choose where to save.

The file holds the whole song at 1×, with your touch response. Practice speed, the A–B loop, hidden parts and volume faders for live parts do not change it. Plug-in delay is removed from the start. The file continues until the last sound dies away, for at most 15 seconds after the song, and ends with a half-second fade.

- **What a video shows.** The keyboard and the notes look as chosen in **Display**, with the colors and shapes of each part. Hidden parts stay hidden, although you hear them. With a **Transparent** background the video is dark. [Note and chord names](#show-note-and-chord-names) have their own setting here. The video lasts until the last note has left the screen and the last sound has died away.
- **How long a video takes.** On an Apple M2, 1080p takes about a third of the song’s length and 4K about as long as the song. At 1080p, a minute of video is about 190 MB. At 4K it is about 520 MB.
- **While it runs.** The app shows the progress and roughly how long it takes. You can keep playing and recording MIDI. You hear Grand Piano without effects, and the sound cannot be changed. **Listen** can be switched at any time in **Real time** and never changes the file. A Mac does not fall asleep by itself, but closing the lid still puts it to sleep. **Cancel** stops the export and removes the unfinished file. An existing file is replaced only when the new one is complete.
- **Before it starts.** Stop WAV recording and disable Master in **Broadcast**. Both need the same instruments. A playing song is paused.
- **Parts with their own instrument.** Those instruments are for live playing. The song uses the instrument and effects in **Sound**, as it does in playback.
- **Warnings.** The app tells you if the file clips at 0 dBFS or a plug-in changed its delay during the export. If notes are missing with **Fast**, try **Real time**.
- **If it fails.** The app tells you why, for example that the disk is full. **Try again** makes the same file once more while the song is still open.

If the app crashes during an export, the next launch removes the unfinished file and shows **Export failed** below the song title. If the file was on a drive that is not connected, it is removed at a later launch. The app remembers the kind of file, the video size, the names in the video and **Listen**.

### CLI Modes & Verification

```bash
# Run headless end-to-end smoke test (SMF demo, offline AudioEngine, High-PDC + Live Bypass,
# Falling/Rising projection across Dark/Transparent/ChromaKey, Retrospective 960 PPQN export & WAL)
cargo run -- --self-test-headless

# Run out-of-process quarantine plugin scan (prints JSON to stdout)
cargo run -- --scan-plugin au
cargo run -- --scan-plugin builtin
cargo run -- --scan-plugin vst3 "/path/to/Instrument.vst3"

# Run full workspace unit, integration, and zero-allocation RT audio tests
cargo test --workspace

# Optional silent output switch and restart test using the default hardware device
cargo test --locked -p msk-audio --test output_switch -- --ignored

# Probe the default output silently at 48 kHz and check the WAV analyzer
cargo test --release --locked -p msk-audio --test output_probe -- --ignored --nocapture
python3 -B tools/test_measure_latency.py

# macOS only. Verify two independent, identically named virtual CoreMIDI inputs
cargo test --locked -p msk-midi --test virtual_inputs -- --ignored

# Strict Clippy lint check (no unwrap/expect/panic/unsafe outside FFI boundaries)
cargo clippy --workspace --all-targets -- -D warnings
```

### Build the downloads

`cargo xtask dist` builds the app for the computer it runs on and puts an installer and a zip into `target/dist`. On Windows it needs [Inno Setup 6](https://jrsoftware.org/isinfo.php).

GitHub does the same for macOS and Windows, but only when a version is released. Pull requests and pushes to `main` start nothing, so run the tests and the lint check above before you merge.

To release a version:

1. Set `version` in `Cargo.toml`, run `cargo check` to update `Cargo.lock`, and merge both into `main`.
2. Push a tag with the same number, for example `git tag v0.1.0 && git push origin v0.1.0`.
3. The [Build](https://github.com/seo1nk/midiseokey/actions/workflows/build.yml) workflow runs the tests, installs each download and runs its self-test. If all of that works, it publishes the downloads under **Releases**.

You can also make the release and its tag on GitHub. It then shows no downloads until the workflow has finished. A release tag cannot be moved or deleted, so fix a failed version under the next number. If only GitHub itself failed, rerun the failed jobs.

---

### Optional instruments

Open **Sound → Change instrument** to switch sounds. On macOS, choose **Scan Audio Units** to list installed Audio Unit instruments. **Open Editor** shows an Audio Unit’s own window, or a plain list of its controls if it has none. No scan is needed for the built-in piano.

#### Play a VST3 instrument

1. Open **Sound → Change instrument** and choose **Scan VST3**. The app checks standard installation folders in the background and runs new or changed plug-ins in a separate scanner process. **Retry failed VST3** repeats failed scans after you resolve authorization or installation issues.
2. Click a **VST3** instrument name to load its default sound into slot 0. Use **Next VST3** to browse additional instruments. Use only trusted plug-ins, since the selected instrument runs inside the app.
3. Choose **Open Editor** to browse presets and adjust the instrument in its own window. If the plug-in starts with an empty rack, load a sound there first. Use **Close Editor** or close the native window to keep playing with the same settings. Switching instruments discards the current one, so [save the sound](#save-and-reopen-your-sound) first if you want it back.
4. Return focus to the control window for computer keyboard shortcuts. Play a MIDI keyboard, use the computer keys, or press **Space** to play the current song. Choose **Built-in Grand Piano** to switch back. The FX chain stays in place.

The host uses 32-bit floating-point audio, routes the first main output to stereo, and sends sample-offset notes and mapped MIDI controllers. The scanner’s editor check is advisory. Some editors only become available after the instrument is running. The picker currently supports one audio class per bundle. VST3 effects are added in [Effects](#add-vst3-effects).

#### Monitor the built-in piano

After loading a plug-in or giving a part its own instrument, open **Sound → Monitor**. The built-in piano remains the default when you launch the app.

| Mode | You hear | Internal Master |
|---|---|---|
| **Direct** | The selected instrument, effects and each part’s own instrument | Same instruments, rendered once and aligned |
| **Low latency** | Built-in Grand Piano without effects | The same instruments and effects, on separate threads |

In **Low latency**, adjust **Monitor volume** for your headphones. **Master reverb** and the plug-in editor affect only the Master. The app reports dropped Master blocks if processing falls behind. Both live notes and song playback follow this routing.

Choose a separate destination under **Broadcast → Audio routing**. Capturing the speaker output will capture the piano in Low latency mode. Switch between phrases because held notes may be cut off during the handoff. Return to **Direct** to hear your plug-in edits or change the shared instrument.

In **Direct**, every instrument must finish within one audio buffer. If they cannot, the app shows **Your sound is breaking up**. Choose **Low latency**, or lighter instruments. A longer buffer helps only when the load is close to the limit.

#### Give each part its own instrument

For example, play a VST3 electric piano on one keyboard and an Audio Unit synth on another.

1. Assign at least two live parts in **MIDI input**.
2. Open **Parts**, select **Live inputs** if a song is loaded, and click the button under **Instrument**.
3. Choose **Built-in Grand Piano**, a VST3 or, on macOS, an Audio Unit. **Same as Sound** returns the part to the shared instrument.
4. Choose what you hear in **Sound → Monitor**. **Direct** plays the real instruments. **Low latency** plays Grand Piano to you and sends the real instruments to Master.

The part keeps its effects when you change its instrument. **Same as Sound** removes them.

Changing one part, reordering parts or switching the monitor does not reload the other instruments. You can change a part’s instrument in either mode, but not while recording WAV. Switch between phrases, because held notes may be cut off. [Save the sound](#save-and-reopen-your-sound) to keep the choices. Each plug-in loads a separate copy, so large sample libraries use more memory.

In **Direct** you hear each part as soon as its instrument answers, and only Master waits for the slowest one. Computer keys and song playback stay on the shared instrument even when their channels match a live part. A part with its own instrument bypasses the shared effects, including reverb. It has [effects of its own](#add-vst3-effects).

If the latency difference exceeds 131,072 samples, the Master mix goes silent and the app displays a warning. Bypass high-latency effects or return to **Direct** to change the setup. Hardware output and video timing are separate from this plug-in correction.

#### Add VST3 effects

Put an equalizer or another effect between an instrument and its reverb.

1. For the shared instrument, open **Sound → Effects**. For a part with its own instrument, open **Parts**, click the button under **Instrument** and choose **Effects**.
2. Choose **Scan VST3** if the list is empty, then click an effect under **Add**. It goes before a closing reverb. A part can also add the built-in **Reverb**.
3. Choose **Edit** to open the effect’s own window. Use the switch to compare the sound with and without it. An effect that is off is darker and marked **Off**. **×** removes it.
4. The sound passes through the numbered cards from left to right. Drag a card to another place, or click **⇄** between two cards to swap them.
5. Click an effect’s name to rename it, for example to tell two equalizers apart. Press **Enter** to keep the name or **Esc** to cancel. An empty name restores the original.

The instrument and the other effects stay loaded through all of these changes. Each instrument can have up to 13 plug-in effects. They need a stereo input and output.

You hear the effects in **Direct**. In **Low latency** you hear Grand Piano without them. Master and WAV files have them in both modes. An effect that delays the sound shows the delay in milliseconds. In **Direct** you hear that delay too, so look for a low-latency or zero-latency setting in the effect. Moving, adding or removing effects is not possible while recording WAV, nor is switching one that adds delay.

To check a trusted effect without sending sound to speakers, run the following command. It plays the built-in piano through the effect and the reverb, then prints how the recorded WAV files differ from the dry sound. Add `"NAME=VALUE"` to set parameters, with values from 0 to 1.

```bash
cargo run --release -p msk-ui --example vst3_effect -- "/path/to/Effect.vst3"
```

#### Save and reopen your sound

A sound file keeps the instruments, effects, their order and names, and the settings inside each plug-in. It also keeps the piano volume, reverb and touch response.

1. Open **Sound** and click **Save** beside **Sound file**. With a MIDI file open, the sound is saved next to it under the same name, such as `song.midiseokey` for `song.mid`. Otherwise the app asks where to save.
2. Later saves update the same file. **Save as…** makes another one.
3. Click **Open…** or drop a `.midiseokey` file onto the control window to load it. Loading replaces the current sound.

Opening a MIDI file also loads the sound saved beside it. If you are already using plug-ins or a part has its own instrument, the app keeps them and asks. Choose **Load it** or **Keep current sound**.

When you quit with plug-ins loaded, the app keeps a copy of the sound. The next launch starts with the built-in piano and asks whether to **Continue with the last session’s sound?**

- **Missing plug-ins.** If a plug-in is not installed or cannot open, the app names it and keeps its settings. Grand Piano plays in place of an instrument, and sound passes through a missing effect unchanged. Saving again does not lose the settings. After installing or authorizing the plug-in, click **Retry**.
- **Other keyboards.** Sounds return to the same parts, or to parts with the same name. If a part is not set up now, its sound stays in the file. Input assignments, part volumes and colors are [remembered separately](#remembered-inputs).
- **Samples.** The file holds settings and not the sample libraries, so another computer needs the same plug-ins and libraries.
- **When you can load.** Stop WAV recording and return to **Direct** first. Load between phrases, because held notes are cut off.

To check without speakers whether a trusted plug-in returns to its saved settings, run the following command. Add `"NAME=VALUE"` to change VST3 parameters first, with values from 0 to 1.

```bash
cargo run --release -p msk-ui --example plugin_state -- "/path/to/Plugin.vst3"
```

#### Check an instrument without speakers

To check a trusted instrument without sending sound to speakers, run the following command with its bundle path. The example measures the default preset's output separately for live MIDI and SMF playback, then restores the built-in piano. It also checks that a reset stops keys that were never released. The `--parts` option adds a second keyboard playing the built-in piano and a 4,096-sample delay on the VST3 path.

```bash
cargo run --release -p msk-ui --example vst3_render -- "/path/to/Instrument.vst3"
cargo run --release -p msk-ui --example vst3_render -- "/path/to/Instrument.vst3" --split
cargo run --release -p msk-ui --example vst3_render -- "/path/to/Instrument.vst3" --parts
```

### VST3 inspection

On macOS and Windows, the scanner loads the native module, enumerates audio classes, queries main audio buses and checks for a native editor. For a bundle containing multiple audio classes, append one of the reported 32-digit hexadecimal class IDs to the command. Vendor logs go to stderr and a successful scan writes a single JSON descriptor to stdout.

The CLI runs plugin code in its own process. The host-side `QuarantineScanner` enforces a timeout and a 4 MiB limit on each output stream. Old cache entries from the filename-based scanner are invalidated.

## Keyboard Shortcuts (Control Window)

| Key | Action |
| :--- | :--- |
| `⌘O` (macOS) / `Ctrl+O` (Windows) | Open a MIDI file |
| `⌘S` (macOS) / `Ctrl+S` (Windows) | Save the last two minutes of live MIDI, also in Focus and ViewOnly |
| `Space` | Play / Pause SMF playback |
| `Esc` | Toggle Focus mode |
| `Z` `S` `X` `D` `C` `V` `G` `B` `H` `N` `J` `M` | Play lower octave (`C3`–`B3`) |
| `Q` `2` `W` `3` `E` `R` `5` `T` `6` `Y` `7` `U` `I` `9` `O` `0` `P` | Play upper octave (`C4`–`E5`) |
| `Shift` (hold) | Sustain Pedal (`CC64 = 127` while held, `0` on release) |

---

## OBS Capture Guide

### Send Master audio to OBS

Use a second audio output with a matching input that OBS can capture. This can be a virtual cable on macOS or Windows, or a separate audio interface with loopback. The app does not install a driver. A second pair of speakers alone will not route audio to OBS.

1. Set **Audio settings…** to your headphones or speakers. Match the virtual cable or loopback device to the same sample rate. For a VST3 sound on stream and a dry piano in your headphones, choose **Sound → Monitor → Low latency**.
2. Open **Broadcast → Audio routing**. Under **Master**, select the cable's playback device or the loopback output, then click **Enable Master**. If the list is empty, check the sample rate and click **Refresh**. Master starts off each session.
3. In OBS, add an audio input capture source for the matching recording endpoint. Exclude desktop audio, the Monitor output and any duplicate app audio capture. For video, use ViewOnly as described below.
4. **Before going live**, click **Test** on each row. The Monitor tone should be audible locally only. The Master tone should register in OBS only. Both outputs have independent volume, mute and stereo meters. The Master test tone goes to the stream if you are live.
5. Play a few notes and mute one side at a time. Make a short recording and check the result. Stop the separate send with **Disable Master**.

Monitor and Master currently require distinct device names. The Master uses the first two channels of its device, or a mono downmix on a single-channel device. The separate output buffers audio independently. ViewOnly follows the measured Master delay while the send is running, and the Monitor delay otherwise. Seeks, loops and speed changes reach each window with its own sound. If the two devices run at slightly different speeds, the app adjusts Master by up to 0.2% to prevent gaps. It never alters the Monitor.

If the picture and sound still differ on a test recording, adjust **Broadcast → OBS offset** from −100 to +300 ms. Positive values delay the ViewOnly picture for both live playing and songs. Your control window does not move. A negative value cannot show a key before you press it, so delay the audio in OBS if the picture is still late. The offset is saved for your next session.

### Recover a Master output

Check **Broadcast → Audio routing** when the Broadcast tab shows a warning.

- **Master overloaded** indicates recent audio gaps. The send automatically resumes with fresh audio once processing catches up. Missing audio cannot be recovered. With a heavy VST3, use **Sound → Monitor → Low latency** to keep the local piano independent of plug-in processing.
- **Master disconnected** means the driver failed or stopped delivering callbacks for more than two seconds. Reconnect the device, then click **Retry Master**. The app uses the same device name, volume and mute setting. It never substitutes your speakers or sends the Monitor mix. Check the meters before continuing the broadcast.
- **Connecting…** opens a silent candidate in the background. **Cancel connection** keeps the preceding route. If opening a replacement fails, you can retry it or dismiss the error and continue with the working device. **Disable Master** turns off the send and cancels any pending connection.

MIDI recording and the retrospective buffer continue independently of the Master device. In **Direct**, the selected plug-in runs on the local audio path, so a plug-in stall can still interrupt local sound.

### Capture the ViewOnly window

1. In **Broadcast**, click **Open ViewOnly** and choose `1280×720`, `1920×1080`, or `1920×360`. For a custom size, click **W** or **H**, type a pixel count and press **Enter**. **Esc** cancels the edit.
2. On macOS, drag the window or enter **X** and **Y** in logical points relative to the display's top-left corner. **Lock** prevents accidental dragging. The app restores the size, display, position, lock state and OBS offset from `~/Library/Application Support/midiseokey/view-only.json`.
3. Choose **Transparent** for alpha or **Green** or **Blue** for keying. Select the **midiseokey — ViewOnly** window in OBS. Keep it on the active desktop. Other windows may cover it.
4. Check the measured size and shadow status in Control, then verify the source in OBS. On a 2× Mac, an odd pixel dimension may leave one extra pixel at the right or bottom of the outer window. If the displayed `window` dimensions exceed the Metal content size, crop the padding or use even dimensions.

See the [macOS capture checks](docs/wave4-validation.md) for results and remaining hardware checks.

---

## License

The code is dual-licensed under `MIT` or `Apache-2.0`.

The [bundled piano SoundFont](assets/README.md) is adapted from [Salamander Grand Piano v3](https://archive.org/details/SalamanderGrandPianoV3) by Alexander Holm, licensed under [CC BY 3.0](https://creativecommons.org/licenses/by/3.0/).

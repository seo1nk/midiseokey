# midiseokey

**Ultra-lightweight, studio-grade MIDI player, recorder, plugin host, and OBS piano visualizer built in Rust + `gpui` 0.3.**

Designed for experienced pianists, live streamers, and video creators who want to perform and record with real instruments (built-in grand piano, SoundFont `.sf2`, macOS AudioUnit v2, VST3) while outputting clean, 120fps+ Falling & Rising visuals to OBS without running a heavy DAW.

---

## Key Features

- **Lock-Free, Zero-Allocation Real-Time Audio Engine (`msk-audio`)**
  - `ScopedDenormalGuard` (`FPCR.FZ` on Apple Silicon / `FTZ + DAZ` on x86_64) prevents denormal CPU spikes.
  - `SubBlockSlicer` splits arbitrary host buffer sizes cleanly into `<= 512`-frame plugin sub-blocks with exact `sample_offset` rebasing.
  - Non-destructive 16-slot `SlotArena`: add, bypass, remove, or reorder FX without disturbing Slot 0 (instrument).
  - High-PDC warning badge (`> 10 ms`) + 1-click **Live Low-Latency Bypass** (drops effective PDC to `0 ms` for acoustic feel while zero-latency FX like Reverb keep running).
  - Ships ready-to-play with a built-in zero-allocation physical-modeling **Grand Piano** (`Slot 0`) and **Concert Reverb** (`Slot 1`), plus macOS AudioUnit v2 (`aumu` / `aufx`) hosting & out-of-process quarantine scanning.
- **Asymmetric A/V Sync & Precision MIDI (`msk-core`, `msk-midi`, `msk-scene`)**
  - **Live performance**: zero artificial audio delay (`sample_offset = 0`), while `LiveVisualDelayQueue` aligns the visual keyboard & rising bars to `buffer + driver_out + effective_pdc - gpu + obs_offset`.
  - **SMF playback**: sample-accurate Format 0 / Format 1 playback with variable tempo maps, CA-031 14-bit `CC88` velocity support, `0.25x–2.00x` speed, click-free Seek & A-B Loop via O(log N) **MIDI State Chase**, and a 128-bucket **Note Density Minimap**.
  - **Always-on 30-minute Retrospective MIDI Capture** (`4.0 MiB` fixed ring buffer) with 5-second silence take splitting and 1-click `960 PPQN` `.mid` export to `./recordings/`.
  - Hardware MIDI feeds audio, recording and drawing through independent SPSC rings. Audio and recording continue while the UI is busy.
  - A recording worker checkpoints a CRC32-protected WAL every second under the OS app data directory (`~/Library/Application Support/midiseokey/recovery/session_<unix_ms>_<pid>.wal` on macOS). On startup, choose **Recover .mid** to export to `./recordings/` or **Discard WAL** to delete that session. Unresolved sessions survive subsequent launches.
- **Broadcast-First `gpui` 0.3 UI & Zero-UI OBS ViewOnly Window (`msk-ui`)**
  - **Unified Falling & Rising modes** (physical key press duration only; `CC64` sustain never bloats note bars).
  - **Anti-flicker Sustain Pedal Ambient** (`PedalSmoother`: `180 ms` attack / `520 ms` release):
    - `Dark` mode: subtle Oklch background gradient shift (`ΔL <= 0.035`).
    - `Transparent` mode: `Alpha = 0` upper playfield + `88 px` localized horizon glow above the 88 keys.
    - `ChromaKey` mode: solid green/blue backdrop with spill-suppressed opaque bars (no outer translucent halo).
  - **0% GPU Idle**: automatically stops scheduling animation frames when paused/static with no moving bars or pedal decay.
  - **Separated OBS `ViewOnlyWindowView`**: zero UI elements by construction, resolution presets (`1280×720`, `1920×1080`, `1920×360`), `WindowBackgroundAppearance::Transparent`, `titlebar: None`, plus macOS `NSWindow.setHasShadow(false)` and `NSProcessInfo` App Nap protection.

---

## Workspace Architecture

```text
midiseokey/
├── docs/
│   ├── prd.md                  # Product Requirements Document (v1.1)
│   └── architecture.md         # Architecture & Detailed Design (v1.1)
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

### Build & Launch GUI

```bash
# Launch with the built-in expressive piano demo ("Nocturne in F")
cargo run --release

# Launch and immediately load an external Standard MIDI File (.mid)
cargo run --release -- path/to/performance.mid
```

### CLI Modes & Verification

```bash
# Run headless end-to-end smoke test (SMF demo, offline AudioEngine, High-PDC + Live Bypass,
# Falling/Rising projection across Dark/Transparent/ChromaKey, Retrospective 960 PPQN export & WAL)
cargo run -- --self-test-headless

# Run out-of-process quarantine plugin scan (prints JSON to stdout)
cargo run -- --scan-plugin au
cargo run -- --scan-plugin builtin

# Run full workspace unit, integration, and zero-allocation RT audio tests
cargo test --workspace

# Strict Clippy lint check (no unwrap/expect/panic/unsafe outside FFI boundaries)
cargo clippy --workspace --all-targets -- -D warnings
```

---

## Keyboard Shortcuts (Control Window)

| Key | Action |
| :--- | :--- |
| `Space` | Play / Pause SMF playback |
| `Esc` | Toggle single-window HUD visibility |
| `Z` `S` `X` `D` `C` `V` `G` `B` `H` `N` `J` `M` | Play lower octave (`C3`–`B3`) |
| `Q` `2` `W` `3` `E` `R` `5` `T` `6` `Y` `7` `U` `I` `9` `O` `0` `P` | Play upper octave (`C4`–`E5`) |
| `Shift` (hold) | Sustain Pedal (`CC64 = 127` while held, `0` on release) |

---

## OBS Capture Guide

1. Click **Open ViewOnly** in the top bar (choose `1280×720`, `1920×1080`, or `1920×360` under **OBS Capture & ViewOnly**).
2. Select **Transparent** (macOS ScreenCaptureKit Window Capture — `NSWindow.setHasShadow(false)` and `NSProcessInfo` App Nap protection are enabled automatically) or **Chroma G / Chroma B** (spill-suppressed fallback for non-alpha capture sources).
3. Capture the borderless **ViewOnly** window in OBS while freely operating transport, recordings, themes, and FX from the main Control window with zero UI bleed.

---

## License

Dual-licensed under `MIT` or `Apache-2.0`.

# Midiseokey Grand Piano

`default_piano.sf2` is an adaptation of [Salamander Grand Piano v3](https://archive.org/details/SalamanderGrandPianoV3) by **Alexander Holm**. The recordings and the adapted SoundFont are licensed under [Creative Commons Attribution 3.0 Unported](https://creativecommons.org/licenses/by/3.0/). Keep this attribution with the sound bank. Credits and license links are also embedded in the SF2 INFO metadata.

## Source and modifications

The source is the [FLAC distribution maintained by sfzinstruments](https://github.com/sfzinstruments/SalamanderGrandPiano/tree/3382bf9496bba2486f5ab0de55a264d1dfc38404/Samples). The build uses 30 sampled notes from A0 through C8 at minor thirds and source velocity layers 3, 9 and 15.

The build trims pre-roll, filters low-frequency rumble, mixes the microphones to mono, resamples to 24 kHz, balances levels and creates crossfaded sustain loops. It packages the result as a 16-bit SoundFont with one preset in bank 0, program 0. The application pans each note across the stereo field. The 88-key range needs at most one semitone of transposition per sample.

## Rebuild

The bank is checked in. Normal builds and playback require no external tools or downloads. To regenerate it, use Python 3.9 or later and FFmpeg (built with 9.1) and point the script at the unpacked FLAC source directory.

```sh
python3 tools/build_piano.py /path/to/SalamanderGrandPiano/Samples
cargo test -p msk-plugin piano::
```

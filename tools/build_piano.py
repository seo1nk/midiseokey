"""Rebuild the bundled SF2 from the FLAC Samples directory listed in assets/README.md.

Usage: python3 tools/build_piano.py /path/to/SalamanderGrandPiano/Samples
Requires ffmpeg and Python 3.9 or later. No dependencies at app build time.
"""
from array import array
from math import cos, log2, pi, sqrt
from pathlib import Path
from struct import pack
from subprocess import check_output
import sys

RATE = 24000
LAYERS = [(3, 0, 48), (9, 49, 92), (15, 93, 127)]
OUTPUT = Path(__file__).resolve().parents[1] / "assets/default_piano.sf2"


def rms(x):
    return sqrt(sum(s * s for s in x) / len(x))


def recording(path, key):
    # Favor the nearer microphone. An equal sum can cancel the fundamental.
    raw = check_output(["ffmpeg", "-v", "error", "-i", str(path), "-t", "3.2",
                        "-af", "highpass=f=18", "-ar", str(RATE), "-ac", "2",
                        "-f", "s16le", "-"])
    stereo = array("h", raw)
    if sys.byteorder == "big":
        stereo.byteswap()
    a, b = stereo[::2], stereo[1::2]
    if rms(a[:RATE]) < rms(b[:RATE]):
        a, b = b, a
    x = [0.8 * l + 0.2 * r for l, r in zip(a, b)]
    # Remove mic pre-roll but retain the hammer. Fade in over half a millisecond.
    threshold = max(map(abs, x)) * 0.055
    onset = next(i for i, v in enumerate(x) if abs(v) > threshold)
    x = x[max(0, onset - 36):]
    for i in range(12):
        x[i] *= i / 12

    # Smooth out level differences between sampled keys. Preserve the early
    # transient and gradually compensate for part of the recorded decay as
    # the player adds its own key- and pedal-dependent envelope.
    attack = rms(x[:3600])
    length = int(RATE * (2.75 - (key - 21) / 87 * 1.8))
    block = RATE // 10
    gains = []
    for i in range(0, length + block, block):
        level = rms(x[max(0, i - block):i + block])
        lift = min(3.2, (attack / max(level, 1)) ** 0.48)
        gains.append(1 + (lift - 1) * min(1, i / (0.65 * RATE)))
    for i in range(length):
        n, f = divmod(i, block)
        x[i] *= gains[n] + (gains[n + 1] - gains[n]) * f / block
    x = x[:length]
    # Search for a phase-compatible splice, then blend into the loop's lead-in.
    fade = int(RATE * 0.16)
    ref = x[-fade::32]
    def correlation(start):
        y = x[start - fade:start:32]
        return sum(a * b for a, b in zip(ref, y)) / (rms(y) + 1e-9)
    start = max(range(length * 54 // 100, length * 68 // 100, 3), key=correlation)
    start = max(range(start - 3, start + 4), key=correlation)
    for i in range(fade):
        mix = 0.5 - 0.5 * cos(pi * i / (fade - 1))
        x[i - fade] += (x[start + i - fade] - x[i - fade]) * mix
    # Keep the recorded attack intact. Level the loop gradually so a held
    # chord does not swell each time the playhead wraps. Measure circular
    # windows so that the gain itself is continuous at the splice.
    loop = x[start:]
    span = len(loop)
    windows = 16
    levels = []
    for n in range(windows):
        center = span * n // windows
        levels.append(rms([loop[i % span] for i in range(center - 1560, center + 1560)]))
    target = rms(loop)
    gains = [min(1.65, (target / max(level, 1)) ** 0.85) for level in levels]
    # Keep the very short treble tails from looping room noise at full level.
    tail = 10 ** (-min(1, max(0, (key - 84) / 12)) * 0.55)
    for i in range(start - fade, length):
        n, f = divmod((i - start) * windows, span)
        g = gains[n] + (gains[(n + 1) % windows] - gains[n]) * f / span
        x[i] *= 1 + (g * tail - 1) * min(1, (i - start + fade) / fade)
    gain = min(8700 / attack, 31000 / max(map(abs, x)))
    # Eight guard samples on each side of the loop for interpolating readers.
    x[-8:] = x[start - 8:start]
    wave = array("h", (round(v * gain) for v in x + x[start:start + 8]))
    if sys.byteorder == "big":
        wave.byteswap()
    return wave.tobytes(), start


def chunk(tag, data):
    return tag + pack("<I", len(data)) + data


def text(tag, value):
    data = value.encode("ascii") + b"\0"
    return chunk(tag, data + b"\0" * (len(data) % 2))


def soundfont(source):
    info = (chunk(b"ifil", pack("<HH", 2, 1)) + text(b"isng", "EMU8000")
            + text(b"INAM", "Midiseokey Grand") + text(b"IENG", "Alexander Holm")
            + text(b"ICOP", "Salamander Grand Piano v3 by Alexander Holm. CC BY 3.0 https://creativecommons.org/licenses/by/3.0/")
            + text(b"ICMT", "https://archive.org/details/SalamanderGrandPianoV3 - adapted for midiseokey. Selected, trimmed, mixed to mono, resampled, leveled and looped."))
    pcm, shdr, ibag, igen = (bytearray() for _ in range(4))
    for key in range(21, 109, 3):
        note = ("C", "D#", "F#", "A")[key % 12 // 3] + str(key // 12 - 1)
        pos = (key - 21) / 87
        for velocity, low, high in LAYERS:
            name = f"{note}v{velocity}"
            wave, loop = recording(source / (name + ".flac"), key)
            start = len(pcm) // 2
            end = start + len(wave) // 2
            pcm.extend(wave + bytes(46 * 2))
            # Key and velocity ranges, amplitude envelope, continuous loop, sample ID.
            ibag.extend(pack("<HH", len(igen) // 4, 0))
            igen.extend(pack("<HBBHBB", 43, 0 if key == 21 else key - 1,
                             127 if key == 108 else key + 1, 44, low, high))
            for op, amount in [(36, round(1200 * log2(6.5 * 0.115 ** pos * 9.21))),
                               (37, 1000), (38, round(1200 * log2((0.145 - 0.08 * pos) * 9.21))),
                               (54, 1), (53, len(shdr) // 46)]:
                igen.extend(pack("<Hh", op, amount))
            shdr.extend(pack("<20sIIIIIBbHH", name.encode(), start, end, start + loop,
                             end - 8, RATE, key, 0, 0, 1))
    preset = pack("<20sHHHIII", b"Midiseokey Grand", 0, 0, 0, 0, 0, 0)
    preset += pack("<20sHHHIII", b"EOP", 0, 0, 1, 0, 0, 0)
    inst = pack("<20sH20sH", b"Grand", 0, b"EOI", len(ibag) // 4)
    ibag.extend(pack("<HH", len(igen) // 4, 0))
    tables = [(b"phdr", preset), (b"pbag", pack("<HHHH", 0, 0, 1, 0)),
              (b"pmod", bytes(10)), (b"pgen", pack("<HHHH", 41, 0, 0, 0)),
              (b"inst", inst), (b"ibag", ibag), (b"imod", bytes(10)),
              (b"igen", igen + bytes(4)), (b"shdr", shdr + b"EOS" + bytes(43))]
    return chunk(b"RIFF", b"sfbk" + chunk(b"LIST", b"INFO" + info)
                 + chunk(b"LIST", b"sdta" + chunk(b"smpl", pcm))
                 + chunk(b"LIST", b"pdta" + b"".join(chunk(*t) for t in tables)))


if __name__ == "__main__":
    OUTPUT.write_bytes(soundfont(Path(sys.argv[1])))

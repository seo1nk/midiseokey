"""同時収録した左のMIDIマーカーと右のアナログ出力を比較する。"""

import argparse
import math
import statistics
import struct
import wave


def samples(data, width):
    if width == 2:
        yield from struct.iter_unpack("<hh", data)
    else:
        for i in range(0, len(data), 6):
            yield (int.from_bytes(data[i:i+3], "little", signed=True),
                   int.from_bytes(data[i+3:i+6], "little", signed=True))


def analyze(wav, expected):
    width, rate = wav.getsampwidth(), wav.getframerate()
    if wav.getnchannels() != 2 or width not in (2, 3) or rate <= 0:
        raise ValueError("16/24 bit ステレオ PCM WAV が必要です")
    scale = 1 << (8 * width - 1)
    hold = math.ceil(rate / 10000)  # 0.1 ms
    quiet = math.ceil(rate / 20)
    window = math.ceil(rate / 10)
    markers, trials = [], []
    last_audio = -1
    left_run = right_run = frame = 0
    while frame < wav.getnframes():
        count = min(8192, wav.getnframes() - frame)
        data = wav.readframes(count)
        if len(data) != count * width * 2:
            raise ValueError("WAV データが途中で終了しました")
        for left, right in samples(data, width):
            left_run = left_run + 1 if abs(left) >= scale * .25 else 0
            right_run = right_run + 1 if abs(right) >= scale * .01 else 0
            start = frame - hold + 1
            if left_run == hold:
                if markers and start - markers[-1] < window + quiet:
                    raise ValueError(f"マーカー間隔不足 (frame {start})")
                markers.append(start)
                trials.append({"marker": start, "status": "missing"})
                if start < quiet or last_audio >= start - quiet:
                    trials[-1]["status"] = "pretrigger"
            if right_run >= hold:
                last_audio = frame
                if trials and trials[-1]["status"] == "missing":
                    delay = start - markers[-1]
                    if 0 <= delay < window and right_run == hold:
                        trials[-1].update(status="ok", onset=start, ms=delay * 1000 / rate)
            frame += 1
    if markers and frame < markers[-1] + window + hold - 1:
        trials[-1]["status"] = "truncated"
    values = sorted(t["ms"] for t in trials if t["status"] == "ok")
    result = dict(rate=rate, bits=8 * width, expected=expected, detected=len(markers),
                  valid=len(values), trials=trials)
    if len(values) == len(markers) == expected and values:
        result.update(median_ms=statistics.median(values),
                      p95_ms=values[math.ceil(.95 * len(values)) - 1],
                      max_ms=values[-1])
    return result


def main():
    import json
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("wav")
    parser.add_argument("--expected", required=True, type=int)
    args = parser.parse_args()
    if args.expected < 1:
        parser.error("--expected は正の整数です")
    try:
        with wave.open(args.wav, "rb") as wav:
            result = analyze(wav, args.expected)
    except (OSError, EOFError, wave.Error, ValueError, struct.error) as exc:
        parser.error(f"WAV 読み込み・解析失敗 {exc}")
    print(json.dumps(result, indent=2))
    return 0 if "median_ms" in result else 1


if __name__ == "__main__":
    raise SystemExit(main())

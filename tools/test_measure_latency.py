import io
import unittest
import wave

from measure_latency import analyze


def recording(delays, width=2, channels=2, tail=3000):
    # 10 kHz では単発ノイズも通るため、20 kHz で2フレーム以上の信号を作る。
    count = 2000 + 4000 * (len(delays) - 1) + tail
    data = bytearray(count * channels * width)

    def pulse(frame, channel, length):
        for i in range(frame, frame + length):
            pos = (channels * i + channel) * width
            data[pos:pos+width] = (-(1 << (8 * width - 2))).to_bytes(
                width, "little", signed=True)

    for i, delay in enumerate(delays):
        marker = 2000 + 4000 * i
        pulse(marker - 500, 0, 1)
        pulse(marker, 0, 20)
        if channels == 2:
            pulse(marker + 3, 1, 1)
            if delay is not None:
                pulse(marker + delay, 1, 20)
    buf = io.BytesIO()
    with wave.open(buf, "wb") as wav:
        wav.setparams((channels, width, 20000, 0, "NONE", ""))
        wav.writeframes(data)
    buf.seek(0)
    return wave.open(buf, "rb")


class LatencyTest(unittest.TestCase):
    def test_statistics(self):
        for width in (2, 3):
            with recording(list(range(400, 0, -20)), width) as wav:
                result = analyze(wav, 20)
                self.assertEqual(result["trials"][0]["onset"], 2400)
                self.assertEqual(result["median_ms"], 10.5)
                self.assertEqual(result["p95_ms"], 19)
                self.assertEqual(result["max_ms"], 20)

    def test_invalid_trials(self):
        with recording([-10, None, 100, 120], tail=500) as wav:
            result = analyze(wav, 4)
            self.assertEqual([t["status"] for t in result["trials"]],
                             ["pretrigger", "missing", "ok", "truncated"])
            self.assertNotIn("median_ms", result)

    def test_window_boundaries(self):
        # 20 kHz, exactly 100 ms is outside the onset window. Include the
        # last sample of a preceding pulse touching the 50 ms quiet interval.
        with recording([0, 1999, 2000, -1019]) as wav:
            result = analyze(wav, 4)
            self.assertEqual([t["status"] for t in result["trials"]],
                             ["ok", "ok", "missing", "pretrigger"])
            self.assertEqual(result["trials"][0]["ms"], 0)
            self.assertEqual(result["trials"][1]["ms"], 99.95)

    def test_marker_count(self):
        with recording([100]) as wav:
            self.assertNotIn("median_ms", analyze(wav, 2))

    def test_format(self):
        for width, channels in [(1, 2), (2, 1)]:
            with recording([100], width, channels) as wav:
                with self.assertRaises(ValueError):
                    analyze(wav, 1)


if __name__ == "__main__":
    unittest.main()

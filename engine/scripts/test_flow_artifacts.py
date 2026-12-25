from contextlib import nullcontext
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from flow_artifacts import (false_seams, flicker, measure, noise_response, overlay_errors, shift_errors,
                            shift_profile, worst_tile_change)


class FlowArtifacts(unittest.TestCase):
    def setUp(self):
        self.base = bytes(4 * 19 * 15)
        self.mid = bytearray(self.base)

    def scores(self, first=None):
        return measure((first or self.base, self.mid, self.base), (19, 15), (3, 2, 14, 11))

    def test_isolated_colour_and_alpha(self):
        self.mid[4 * (19 * 6 + 8) + 3] = 255
        self.assertEqual(self.scores(), (0, 0, 0))
        self.mid[4 * (19 * 6 + 8) + 2] = 19
        self.assertEqual(self.scores(), (1, 0, 1))
        self.assertEqual(self.scores(self.mid), (1, 0, 0))

    def test_aligned_runs(self):
        for axis, edge, expected in ((0, 8, 11), (1, 8, 14), (0, 9, 0)):
            for y in range(15):
                for x in range(19):
                    self.mid[4 * (19 * y + x)] = 80 if (x, y)[axis] >= edge else 0
            self.assertEqual(self.scores()[1], expected)

    def test_short_edges_and_smooth_ramps(self):
        for y in range(15):
            for x in range(19):
                self.mid[4 * (19 * y + x)] = min(255, max(0, 30 * (x - 4)))
        self.assertEqual(self.scores()[1], 0)
        for y in range(4, 7):
            self.mid[4 * (19 * y + 8) + 1] = 100
        self.assertEqual(self.scores()[1], 0)

    def test_reference_separates_real_edges_from_seams(self):
        size = (19, 15)
        crop = (3, 2, 14, 11)
        for axis, expected in ((0, 11), (1, 14)):
            for y in range(15):
                for x in range(19):
                    self.mid[4 * (19 * y + x) + 1] = 20 if (x, y)[axis] >= 8 else 0
            self.assertEqual(false_seams(self.mid, self.base, size, crop), expected)
            self.assertEqual(false_seams(self.mid, self.mid, size, crop), 0)
        for x in range(3, 17):
            self.mid[4 * (19 * 8 + x) + 1] = 18
        self.assertEqual(false_seams(self.mid, self.base, size, crop), 0)
        with self.assertRaises(ValueError):
            false_seams(self.mid, b"", size, crop)
        with self.assertRaises(ValueError):
            false_seams(self.mid, self.base, size, (0, 1, 20, 10))

    def test_letter_tile_reference_limit(self):
        # A spurious 32x16 patch has 96 grid-aligned edge pixels.
        background = bytes(4 * 64 * 48)
        tile = bytearray(background)
        for y in range(16, 32):
            start = 4 * (64 * y + 16)
            tile[start:start + 4 * 32] = bytes([80, 80, 80, 0]) * 32
        with nullcontext(tempfile.mkdtemp()) as tmp:
            flat, generated = Path(tmp) / "flat", Path(tmp) / "tile"
            flat.write_bytes(background)
            generated.write_bytes(tile)
            command = [sys.executable, Path(__file__).with_name("flow_artifacts.py"),
                       flat, generated, flat, "--size", "64", "48", "--crop", "0", "0", "64", "48"]

            def status(*args):
                return subprocess.run(command + list(args), capture_output=True).returncode

            self.assertEqual(status("--max-false-seams", "0"), 2)
            self.assertEqual(status("--reference", flat, "--max-false-seams", "-1"), 2)
            self.assertEqual(status("--reference", flat, "--max-false-seams", "95"), 1)
            self.assertEqual(status("--reference", flat, "--max-false-seams", "96"), 0)
            self.assertEqual(status("--reference", generated, "--max-false-seams", "0"), 0)
            mask = Path(tmp) / "mask"
            mask.write_bytes(tile[::4])
            self.assertEqual(status("--overlay-mask", mask), 2)
            output = subprocess.check_output(
                command + ["--reference", flat, "--overlay-mask", mask], text=True)
            self.assertIn("overlay RGB MAE 80.0000, channels over 30 levels 1536", output)
            self.assertIn("surroundings RGB MAE 0.0000, channels over 30 levels 0", output)

    def test_whole_frame_transition(self):
        with nullcontext(tempfile.mkdtemp()) as tmp:
            first, mid, last = (Path(tmp) / s for s in ("first", "mid", "last"))
            first.write_bytes(self.base)
            last.write_bytes(bytes([60, 90, 30, 0]) * (19 * 15))

            def check(rgb, cut, dissolve=False):
                mid.write_bytes(rgb)
                for kind, expected in (("cut", cut), ("motion", not cut), ("dissolve", dissolve)):
                    cmd = [sys.executable, Path(__file__).with_name("flow_artifacts.py"),
                           first, mid, last, "--size", "19", "15", "--crop", "3", "2", "14", "11",
                           "--expect-transition", kind]
                    self.assertEqual(subprocess.run(cmd, capture_output=True).returncode, int(not expected))

            check(bytes([0, 0, 0, 255]) * (19 * 15), True)
            check(last.read_bytes(), True)
            # A patch copied from the other endpoint outside the crop still fails.
            check(last.read_bytes()[:4] + self.base[4:], False)
            check(bytes([30, 45, 15, 255]) * (19 * 15), False, True)

            # A newly visible line should fade at its original coordinates.
            # Moving it by one row still passes the more general motion check.
            last.write_bytes(bytes([0, 100, 200, 0]) * 19 + self.base[19 * 4:])
            line = bytes([0, 50, 99, 255]) * 19
            check(line + self.base[19 * 4:], False, True)
            check(self.base[:19 * 4] + line + self.base[38 * 4:], False)

    def test_partial_flash(self):
        # A bright flash covers four fifths of each row. The last four
        # columns form a stationary cyan stripe outside the metric crop.
        def image(level, line=220):
            return (bytes([level, level, level, 255]) * 16 + bytes([0, line, line, 255]) * 4) * 16

        with nullcontext(tempfile.mkdtemp()) as tmp:
            first, mid, last = (Path(tmp) / s for s in ("first", "mid", "last"))
            first.write_bytes(image(15))
            last.write_bytes(image(255))
            cmd = [sys.executable, Path(__file__).with_name("flow_artifacts.py"),
                   first, mid, last, "--size", "20", "16", "--crop", "2", "2", "12", "12",
                   "--expect-transition", "dissolve", "--phase"]

            def result(step, count):
                return subprocess.run(cmd + [str(step), str(count)], capture_output=True).returncode

            for step in (1, 2, 3):
                mid.write_bytes(image(15 + step * 60))
                self.assertEqual(result(step, 4), 0)
            self.assertEqual(result(1, 4), 1)
            mid.write_bytes(image(195, line=218))
            self.assertEqual(result(3, 4), 1)
            for step in (0, 4, 5):
                self.assertEqual(result(step, 4), 2)

    def test_invalid_inputs(self):
        for crop in ((0, 0, 20, 10), (1, -1, 10, 10), (0, 0, 3, 4)):
            with self.assertRaises(ValueError):
                measure([self.base] * 3, (19, 15), crop)
        with self.assertRaises(ValueError):
            self.scores(b"x")

    def test_shift_compensation(self):
        self.mid[4 * (19 * 2 + 3)] = 100
        moved = bytearray(self.base)
        index = 4 * (19 * 3 + 4)
        moved[index:index + 4] = bytes([100, 30, 0, 255])
        self.assertEqual(shift_errors(self.mid, moved, (19, 15), (3, 2, 15, 12)), 0)
        moved[index:index + 4] = bytes([69, 31, 0, 255])
        self.assertEqual(shift_errors(self.mid, moved, (19, 15), (3, 2, 15, 12)), 2)
        with self.assertRaises(ValueError):
            shift_errors(self.mid, moved, (19, 15), (3, 2, 16, 12))
        with self.assertRaises(ValueError):
            shift_errors(self.mid, b"", (19, 15), (3, 2, 15, 12))

    def test_shift_profile_distinguishes_periodic_error(self):
        size = (19, 15)
        crop = (3, 2, 15, 12)
        self.assertEqual(shift_profile(self.base, self.base, size, crop), (0, 0.0))
        uniform = bytes([5, 5, 5, 255]) * (19 * 15)
        self.assertEqual(shift_profile(self.base, uniform, size, crop), (0, 0.0))
        # A low-amplitude stripe in one of eight columns misses the >30 gate.
        stripe = bytearray(self.base)
        for row in range(15):
            for col in (1, 9, 17):
                stripe[4 * (19 * row + col)] = 20
        count, spread = shift_profile(self.base, stripe, size, crop)
        self.assertEqual(count, 0)
        self.assertAlmostEqual(spread, 7 ** 0.5)
        self.assertEqual(shift_profile(self.base, stripe, size, (0, 0, 7, 8)), (0, None))

    def test_tile_regression_despite_lower_mean_error(self):
        # A large improvement hides a damaged two-column strip in the frame average.
        target = bytes([20, 20, 20, 255]) * (35 * 4)
        baseline = bytes([30, 30, 30, 255]) * (35 * 4)
        mid = (bytes([255] * 4) + bytes([20, 20, 20, 0]) * 32 + bytes([5, 5, 5, 0]) * 2) * 4
        args = ((35, 4), (1, 0, 34, 4))
        self.assertEqual(worst_tile_change(mid, baseline, target, *args), (5, (33, 0, 2, 4)))
        self.assertEqual(worst_tile_change(target, baseline, target, *args)[0], -10)
        with self.assertRaises(ValueError):
            worst_tile_change(mid, baseline[:-1], target, *args)
        with self.assertRaises(ValueError):
            worst_tile_change(mid, baseline, target, (35, 4), (1, 0, 35, 4))

    def test_tile_limit(self):
        with nullcontext(tempfile.mkdtemp()) as tmp:
            ref, mid = (Path(tmp) / s for s in ("ref", "mid"))
            ref.write_bytes(self.base)
            mid.write_bytes(bytes([6, 0, 0, 255]) * (19 * 15))
            cmd = [sys.executable, Path(__file__).with_name("flow_artifacts.py"),
                   ref, mid, ref, "--size", "19", "15", "--crop", "0", "0", "19", "15"]

            def result(*args):
                return subprocess.run(cmd + list(args), capture_output=True).returncode

            self.assertEqual(result("--baseline", ref), 2)
            self.assertEqual(result("--reference", ref, "--max-tile-regression", "1"), 2)
            cmd.extend(["--baseline", ref, "--reference", ref, "--max-tile-regression"])
            self.assertEqual(result("2"), 0)
            self.assertEqual(result("1.99"), 1)
            for limit in ("nan", "inf", "-1"):
                self.assertEqual(result(limit), 2)

    def test_missing_and_doubled_icon(self):
        # A displaced icon loses its red stroke and leaves a second stroke
        # outside the mask. Ignore the bright pixel beyond the crop.
        mask = bytes([0, 255, 0, 0])
        target = bytes([0] * 4 + [90, 30, 0, 255] + [0] * 8)
        mid = bytes([0] * 8 + [90, 30, 0, 0] + [255] * 4)
        args = ((4, 1), (1, 0, 2, 1))
        self.assertEqual(overlay_errors(mid, target, mask, *args), [(40, 1), (40, 1)])
        self.assertEqual(overlay_errors(mid, mid, bytes(4), *args), [(None, 0), (0, 0)])
        with self.assertRaises(ValueError):
            overlay_errors(mid, target, mask[:-1], *args)

    def test_noise_response_ignores_small_changes_and_alpha(self):
        mid = bytes(16)
        noisy = bytes([24, 24, 24, 255, 25, 24, 24, 0, 0, 73, 0, 0, 255, 255, 255, 0])
        self.assertEqual(noise_response(mid, noisy, (4, 1), (0, 0, 3, 1)), 200 / 3)
        self.assertEqual(noise_response(mid, noisy, (4, 1), (0, 0, 1, 1)), 0)
        with self.assertRaises(ValueError):
            noise_response(mid, noisy[:-1], (4, 1), (0, 0, 3, 1))

    def test_flicker_scores_changing_errors_only(self):
        dark, light = bytes([10, 10, 10, 0] * 4), bytes([50, 50, 50, 255] * 4)
        high = bytes([56, 56, 56, 0] * 4)
        args = ((4, 1), (1, 0, 2, 1))
        self.assertEqual(flicker(bytes([16, 16, 16, 0] * 4), dark, high, light, *args), 0)
        self.assertEqual(flicker(bytes([4, 4, 4, 0] * 4), dark, high, light, *args), 12)
        with self.assertRaises(ValueError):
            flicker(dark, dark, high, light, (4, 1), (3, 0, 2, 1))

    def test_stability_limits(self):
        with nullcontext(tempfile.mkdtemp()) as tmp:
            ref, mid = (Path(tmp) / s for s in ("ref", "mid"))
            ref.write_bytes(self.base)
            mid.write_bytes(bytes([90, 0, 0, 255]) * (19 * 15))
            cmd = [sys.executable, Path(__file__).with_name("flow_artifacts.py"),
                   ref, mid, ref, "--size", "19", "15", "--crop", "0", "0", "19", "15"]

            def result(*args):
                return subprocess.run(cmd + list(args), capture_output=True).returncode

            self.assertEqual(result("--noisy", ref, "--max-noisy-pixels", "100"), 0)
            self.assertEqual(result("--noisy", ref, "--max-noisy-pixels", "99"), 1)
            self.assertEqual(result("--max-noisy-pixels", "1"), 2)
            self.assertEqual(result("--earlier", ref, ref), 2)
            earlier = ("--reference", ref, "--earlier", ref, ref, "--max-flicker")
            self.assertEqual(result(*earlier, "30"), 0)
            self.assertEqual(result(*earlier, "29.9"), 1)
            self.assertEqual(result(*earlier, "nan"), 2)


if __name__ == "__main__":
    unittest.main()

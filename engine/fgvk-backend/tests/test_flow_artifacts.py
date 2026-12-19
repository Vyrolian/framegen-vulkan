import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from flow_artifacts import false_seams, measure, shift_errors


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
        with tempfile.TemporaryDirectory() as tmp:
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


if __name__ == "__main__":
    unittest.main()

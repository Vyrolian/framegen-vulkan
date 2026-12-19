import unittest

from flow_artifacts import measure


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

    def test_invalid_inputs(self):
        for crop in ((0, 0, 20, 10), (1, -1, 10, 10), (0, 0, 3, 4)):
            with self.assertRaises(ValueError):
                measure([self.base] * 3, (19, 15), crop)
        with self.assertRaises(ValueError):
            self.scores(b"x")


if __name__ == "__main__":
    unittest.main()

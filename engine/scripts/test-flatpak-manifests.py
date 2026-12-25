#!/usr/bin/env python3
"""Check that every Flatpak manifest builds the renderer."""

from pathlib import Path
import unittest


ENGINE_ROOT = Path(__file__).resolve().parents[1]


class FlatpakManifestTests(unittest.TestCase):
    def test_every_runtime_builds_the_renderer_for_both_architectures(self):
        directory = ENGINE_ROOT / "dist/flatpak/fgvk-render"
        for runtime in (directory / "runtime-versions.txt").read_text().splitlines():
            if not runtime or runtime.startswith("#"):
                continue
            with self.subTest(runtime=runtime):
                manifest = (directory / f"org.freedesktop.Platform.VulkanLayer.fgvkrender_{runtime}.yml").read_text()
                for build in ('64 lib64', '32 lib/i386-linux-gnu'):
                    self.assertEqual(manifest.count(f'build-release.sh "$FLATPAK_DEST" {build} '), 1)
                self.assertNotIn("cmake", manifest)


if __name__ == "__main__":
    unittest.main()

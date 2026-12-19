"""Measure local artifact indicators on native RGBA8 replays."""

import argparse
from pathlib import Path


def measure(frames, size, crop):
    """Count RGB spikes, runs of grid-aligned edges and transient changes."""
    width, height = size
    x, y, w, h = crop
    if w < 4 or h < 4 or min(x, y) < 0 or x + w > width or y + h > height:
        raise ValueError("Expected an in-bounds crop at least 4 by 4")
    if len(frames) != 3 or any(len(f) != width * height * 4 for f in frames):
        raise ValueError("Expected three complete RGBA8 frames")
    first, mid, last = frames
    stride = 4 * width
    spikes = transients = seams = 0

    # A spike lies outside the range of all four spatial neighbours.
    # A transient disagrees with two similar endpoints. Real moving detail
    # can also satisfy this test, so compare the same crop across builds.
    for row in range(y + 1, y + h - 1):
        for col in range(x + 1, x + w - 1):
            start = row * stride + col * 4
            spike = transient = False
            for i in range(start, start + 3):
                n = mid[i - 4], mid[i + 4], mid[i - stride], mid[i + stride]
                spike |= mid[i] > max(n) + 18 or mid[i] < min(n) - 18
                transient |= abs(first[i] - last[i]) <= 8 and (
                    mid[i] > max(first[i], last[i]) + 18 or mid[i] < min(first[i], last[i]) - 18
                )
            spikes += spike
            transients += transient

    # Keep the 8-pixel lattice in native coordinates, even in offset crops.
    # Count the length of sharp runs with much flatter sides, in both axes.
    for origin, length, step, across, span, advance in (
        (x, w, 4, y, h, stride), (y, h, stride, x, w, 4)
    ):
        for edge in range(origin + 2, origin + length - 1):
            if edge % 8:
                continue
            run = 0
            for pos in range(across, across + span):
                start = edge * step + pos * advance
                for i in range(start, start + 3):
                    jump = abs(mid[i] - mid[i - step])
                    if jump > 18 and jump > 2 * max(
                        abs(mid[i + step] - mid[i]), abs(mid[i - step] - mid[i - 2 * step])
                    ):
                        run += 1
                        seams += 4 if run == 4 else int(run > 4)
                        break
                else:
                    run = 0
    return spikes, seams, transients


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("frames", type=Path, nargs=3, help="first, generated and last RGBA8 files")
    parser.add_argument("--size", type=int, nargs=2, default=(2560, 1440))
    parser.add_argument("--crop", type=int, nargs=4, required=True, metavar=("X", "Y", "W", "H"))
    parser.add_argument("--limits", type=int, nargs=3, metavar=("SPIKES", "SEAMS", "TRANSIENTS"))
    args = parser.parse_args()
    values = measure([p.read_bytes() for p in args.frames], args.size, args.crop)
    print("spikes %d, seam pixels %d, transient pixels %d" % values)
    if args.limits and any(v > limit for v, limit in zip(values, args.limits)):
        raise SystemExit(1)

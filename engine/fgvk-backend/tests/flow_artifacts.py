"""Measure local artifact indicators on native RGBA8 replays."""

import argparse
from pathlib import Path


def shift_errors(mid, shifted, size, crop):
    """Count RGB channels changing by >30 after a (+1,+1) input translation."""
    width, height = size
    x, y, w, h = crop
    if len(mid) != width * height * 4 or len(shifted) != len(mid):
        raise ValueError("Expected two complete RGBA8 frames")
    if min(x, y) < 0 or min(w, h) <= 0 or x + w >= width or y + h >= height:
        raise ValueError("Both crops must fit after shifting one pixel right and down")
    offset = 4 * (width + 1)
    count = 0
    for row in range(y, y + h):
        start = 4 * (row * width + x)
        for pos in range(start, start + w * 4, 4):
            for i in range(pos, pos + 3):
                count += abs(mid[i] - shifted[i + offset]) > 30
    return count


def grid_lines(size, crop):
    """Yield the start, normal step, span and stride of each interior grid line."""
    width, height = size
    x, y, w, h = crop
    if w < 4 or h < 4 or min(x, y) < 0 or x + w > width or y + h > height:
        raise ValueError("Expected an in-bounds crop at least 4 by 4")
    stride = 4 * width
    for origin, length, step, across, span, advance in (
        (x, w, 4, y, h, stride), (y, h, stride, x, w, 4)
    ):
        first = origin + 2  # Two samples before the edge and two starting at it.
        for edge in range(first + (-first % 8), origin + length - 1, 8):
            yield edge * step + across * advance, step, span, advance


def false_seams(mid, reference, size, crop):
    """Count sharp luma runs where the same-phase reference is locally flat."""
    if len(mid) != size[0] * size[1] * 4 or len(reference) != len(mid):
        raise ValueError("Expected two complete RGBA8 frames")

    def luma(frame, i):
        return (frame[i] + 2 * frame[i + 1] + frame[i + 2]) // 4

    seams = 0
    for start, step, span, advance in grid_lines(size, crop):
        run = 0
        for i in range(start, start + span * advance, advance):
            a, b, c, d = (luma(mid, i + k * step) for k in (-2, -1, 0, 1))
            if abs(b - c) > 2 * max(abs(a - b), abs(c - d)) + 9:
                a, b, c, d = (luma(reference, i + k * step) for k in (-2, -1, 0, 1))
                if max(abs(a - b), abs(b - c), abs(c - d)) <= 8:
                    run += 1
                    seams += 4 if run == 4 else int(run > 4)
                    continue
            run = 0
    return seams


def measure(frames, size, crop):
    """Count RGB spikes, runs of grid-aligned edges and transient changes."""
    width, height = size
    x, y, w, h = crop
    lines = list(grid_lines(size, crop))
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
    for start, step, span, advance in lines:
        run = 0
        for pos in range(start, start + span * advance, advance):
            for i in range(pos, pos + 3):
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
    parser.add_argument("--shifted", type=Path, help="output with both inputs moved right and down one pixel")
    parser.add_argument("--reference", type=Path, help="withheld RGBA8 target at the generated phase")
    parser.add_argument("--max-false-seams", type=int, help="limit grid seam pixels on flat reference regions")
    args = parser.parse_args()
    if args.max_false_seams is not None and (not args.reference or args.max_false_seams < 0):
        parser.error("--max-false-seams requires --reference and a nonnegative limit")
    frames = [p.read_bytes() for p in args.frames]
    values = measure(frames, args.size, args.crop)
    print("spikes %d, seam pixels %d, transient pixels %d" % values)
    failed = args.limits and any(v > limit for v, limit in zip(values, args.limits))
    if args.reference:
        count = false_seams(frames[1], args.reference.read_bytes(), args.size, args.crop)
        print("seam pixels on flat reference regions %d" % count)
        if args.max_false_seams is not None and count > args.max_false_seams:
            failed = True
    if args.shifted:
        errors = shift_errors(frames[1], args.shifted.read_bytes(), args.size, args.crop)
        print("shift errors %d of %d RGB channels" % (errors, 3 * args.crop[2] * args.crop[3]))
    if failed:
        raise SystemExit(1)

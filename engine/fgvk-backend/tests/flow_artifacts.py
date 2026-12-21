"""Measure local artifact indicators on native RGBA8 replays."""

import argparse
import math
import statistics
from pathlib import Path


def held_source(frames):
    """Identify a complete endpoint copy. Ignore the synthesized alpha channel."""
    first, mid, last = frames
    for label, src in (("first", first), ("last", last)):
        if all(mid[c::4] == src[c::4] for c in range(3)):
            return label
    return None


def is_dissolve(frames, step, count):
    """Allow one level of RGB8 rounding, but no displacement of the fading detail."""
    first, mid, last = frames
    for channel in range(3):
        samples = zip(first[channel::4], mid[channel::4], last[channel::4])
        if any(abs(count * m - (count - step) * a - step * b) > count for a, m, b in samples):
            return False
    return True


def shift_profile(mid, shifted, size, crop):
    """Measure compensated (+1,+1) RGB errors and their variation over the 8x8 grid."""
    width, height = size
    x, y, w, h = crop
    if len(mid) != width * height * 4 or len(shifted) != len(mid):
        raise ValueError("Expected two complete RGBA8 frames")
    if min(x, y) < 0 or min(w, h) <= 0 or x + w >= width or y + h >= height:
        raise ValueError("Both crops must fit after shifting one pixel right and down")
    offset = 4 * (width + 1)
    count = 0
    sums = [0] * 64
    samples = [0] * 64
    for row in range(y, y + h):
        for col in range(x, x + w):
            pos = 4 * (row * width + col)
            phase = (row % 8) * 8 + col % 8
            samples[phase] += 1
            for i in range(pos, pos + 3):
                delta = abs(mid[i] - shifted[i + offset])
                count += delta > 30
                sums[phase] += delta
    if not all(samples):
        return count, None
    # Give each phase equal weight even when the crop ends inside a cell.
    means = [s / n for s, n in zip(sums, samples)]
    mean = statistics.fmean(means)
    return count, statistics.pstdev(means) / mean if mean else 0.0


def shift_errors(mid, shifted, size, crop):
    """Count RGB channels changing by >30 after a (+1,+1) input translation."""
    return shift_profile(mid, shifted, size, crop)[0]


def overlay_errors(mid, target, mask, size, crop):
    """Measure RGB error on known overlay pixels and their surroundings separately."""
    width, height = size
    x, y, w, h = crop
    if len(mask) != width * height or len(mid) != 4 * len(mask) or len(target) != len(mid):
        raise ValueError("Expected complete RGBA8 images and a one-byte-per-pixel mask")
    if min(x, y) < 0 or min(w, h) <= 0 or x + w > width or y + h > height:
        raise ValueError("Overlay crop must fit the frame")
    # Keep errors in vacated pixels visible when a duplicate stroke lands
    # outside the glyph. Alpha is not a displayed colour channel.
    totals = [[0, 0, 0], [0, 0, 0]]
    for row in range(y, y + h):
        start = row * width + x
        for pos in range(start, start + w):
            bucket = totals[mask[pos] == 0]
            bucket[0] += 3
            for i in range(4 * pos, 4 * pos + 3):
                delta = abs(mid[i] - target[i])
                bucket[1] += delta
                bucket[2] += delta > 30
    return [(error / n if n else None, large) for n, error, large in totals]


def worst_tile_change(mid, baseline, target, size, crop):
    """Return the largest signed change in RGB MAE and its crop-relative tile in frame coordinates."""
    width, height = size
    x, y, w, h = crop
    if any(len(frame) != width * height * 4 for frame in (mid, baseline, target)):
        raise ValueError("Expected three complete RGBA8 frames")
    if min(x, y) < 0 or min(w, h) <= 0 or x + w > width or y + h > height:
        raise ValueError("Comparison crop must fit the frame")
    worst = -math.inf
    for top in range(y, y + h, 32):
        th = min(32, y + h - top)
        for left in range(x, x + w, 32):
            tw = min(32, x + w - left)
            delta = 0
            for row in range(top, top + th):
                start = 4 * (row * width + left)
                for pos in range(start, start + 4 * tw, 4):
                    for i in (pos, pos + 1, pos + 2):
                        delta += abs(mid[i] - target[i]) - abs(baseline[i] - target[i])
            change = delta / (3 * tw * th)
            if change > worst:
                worst, tile = change, (left, top, tw, th)
    return worst, tile


def crop_bytes(frame, size, crop):
    """Yield the interleaved RGBA bytes of each crop row."""
    width, height = size
    x, y, w, h = crop
    if len(frame) != width * height * 4:
        raise ValueError("Expected a complete RGBA8 frame")
    if min(x, y) < 0 or min(w, h) <= 0 or x + w > width or y + h > height:
        raise ValueError("Crop must fit the frame")
    for row in range(y, y + h):
        start = 4 * (row * width + x)
        yield frame[start:start + 4 * w]


def noise_response(mid, noisy, size, crop):
    """Return the percentage of pixels whose mean RGB change exceeds 24 levels after noise on the inputs."""
    changed = 0
    for a, b in zip(crop_bytes(mid, size, crop), crop_bytes(noisy, size, crop)):
        for i in range(0, len(a), 4):
            changed += abs(a[i] - b[i]) + abs(a[i + 1] - b[i + 1]) + abs(a[i + 2] - b[i + 2]) > 72
    return 100 * changed / (crop[2] * crop[3])


def flicker(earlier, earlier_target, mid, target, size, crop):
    """Mean absolute RGB change of the signed error between two consecutive outputs. A constant error scores zero."""
    total = 0
    rows = [crop_bytes(frame, size, crop) for frame in (earlier, earlier_target, mid, target)]
    for a, s, b, t in zip(*rows):
        for c in range(3):
            total += sum(abs((p - q) - (m - n)) for p, q, m, n in zip(a[c::4], s[c::4], b[c::4], t[c::4]))
    return total / (3 * crop[2] * crop[3])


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
    parser.add_argument("--expect-transition", choices=("cut", "motion", "dissolve"),
                        help="check for a held input, a non-held frame, or a full-frame dissolve")
    parser.add_argument("--phase", type=int, nargs=2, metavar=("STEP", "MULTIPLIER"),
                        help="generated phase for a dissolve, default 1 2")
    parser.add_argument("--shifted", type=Path, help="output with both inputs moved right and down one pixel")
    parser.add_argument("--reference", type=Path, help="withheld RGBA8 target at the generated phase")
    parser.add_argument("--baseline", type=Path, help="previous RGBA8 output for the same pair and phase")
    parser.add_argument("--max-tile-regression", type=float, metavar="LEVELS",
                        help="maximum increase in RGB MAE on any 32x32 tile against the baseline")
    parser.add_argument("--overlay-mask", type=Path, help="raw R8 mask of known overlay pixels at the target phase")
    parser.add_argument("--max-false-seams", type=int, help="limit grid seam pixels on flat reference regions")
    parser.add_argument("--noisy", type=Path, help="output for the same pair with +/-1 level of noise on both inputs")
    parser.add_argument("--max-noisy-pixels", type=float, metavar="PERCENT",
                        help="maximum share of crop pixels changing by more than 24 levels under input noise")
    parser.add_argument("--earlier", type=Path, nargs=2, metavar=("OUTPUT", "TARGET"),
                        help="generated frame and withheld target one step earlier, to score flicker")
    parser.add_argument("--max-flicker", type=float, metavar="LEVELS", help="maximum mean change of the signed error")
    args = parser.parse_args()
    if args.phase and (args.expect_transition != "dissolve" or not 0 < args.phase[0] < args.phase[1]):
        parser.error("--phase requires a dissolve and 0 < STEP < MULTIPLIER")
    if args.overlay_mask and not args.reference:
        parser.error("--overlay-mask requires --reference")
    if args.baseline and not args.reference:
        parser.error("--baseline requires --reference")
    limit = args.max_tile_regression
    if limit is not None and (not args.baseline or not math.isfinite(limit) or limit < 0):
        parser.error("--max-tile-regression requires --baseline and a finite nonnegative limit")
    if args.max_false_seams is not None and (not args.reference or args.max_false_seams < 0):
        parser.error("--max-false-seams requires --reference and a nonnegative limit")
    for name, value, needs in (("--max-noisy-pixels", args.max_noisy_pixels, args.noisy),
                               ("--max-flicker", args.max_flicker, args.earlier)):
        if value is not None and (not needs or not math.isfinite(value) or value < 0):
            parser.error(f"{name} requires its input and a finite nonnegative limit")
    if args.earlier and not args.reference:
        parser.error("--earlier requires --reference")
    frames = [p.read_bytes() for p in args.frames]
    values = measure(frames, args.size, args.crop)
    print("spikes %d, seam pixels %d, transient pixels %d" % values)
    failed = args.limits and any(v > limit for v, limit in zip(values, args.limits))
    if args.expect_transition == "dissolve":
        step, count = args.phase or (1, 2)
        matched = is_dissolve(frames, step, count)
        print(f"dissolve at {step}/{count}", "yes" if matched else "no")
        if not matched:
            failed = True
    elif args.expect_transition:
        held = held_source(frames)
        print("whole-frame RGB copy", held or "none")
        if (held is not None) != (args.expect_transition == "cut"):
            failed = True
    if args.reference:
        target = args.reference.read_bytes()
        count = false_seams(frames[1], target, args.size, args.crop)
        print("seam pixels on flat reference regions %d" % count)
        if args.max_false_seams is not None and count > args.max_false_seams:
            failed = True
        if args.baseline:
            change, tile = worst_tile_change(frames[1], args.baseline.read_bytes(), target, args.size, args.crop)
            print(f"Worst tile RGB MAE change {change:+.5f} at {tile}")
            if limit is not None and change > limit:
                failed = True
        if args.overlay_mask:
            scores = overlay_errors(frames[1], target, args.overlay_mask.read_bytes(), args.size, args.crop)
            for name, (mean, large) in zip(("overlay", "surroundings"), scores):
                if mean is not None:
                    print(f"{name} RGB MAE {mean:.4f}, channels over 30 levels {large}")
    if args.shifted:
        errors, spread = shift_profile(frames[1], args.shifted.read_bytes(), args.size, args.crop)
        print("shift errors %d of %d RGB channels" % (errors, 3 * args.crop[2] * args.crop[3]))
        if spread is not None:
            print(f"8x8 relative RMS of shift error {spread:.2%}")
    if args.noisy:
        share = noise_response(frames[1], args.noisy.read_bytes(), args.size, args.crop)
        print(f"pixels changed by input noise {share:.3f}%")
        if args.max_noisy_pixels is not None and share > args.max_noisy_pixels:
            failed = True
    if args.earlier:
        score = flicker(*(p.read_bytes() for p in args.earlier), frames[1], target, args.size, args.crop)
        print(f"flicker {score:.4f} levels")
        if args.max_flicker is not None and score > args.max_flicker:
            failed = True
    if failed:
        raise SystemExit(1)

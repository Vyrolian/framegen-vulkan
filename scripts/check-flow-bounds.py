#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
"""Prove that no picture makes a number inside the trained networks overflow in half precision.

The weights are fixed, so the largest value that any input could cause follows from their signs and sizes. Every
bound holds for all inputs in the stated ranges at once, for sums in any order, and includes the rounding of each
step. It covers the arithmetic of the networks, not the shaders around them.
"""

import math
import struct
import sys
from pathlib import Path

SLEET = Path(__file__).resolve().parent.parent / "engine/fgvk-backend/src/shaders/optical_flow/sleet"
LARGEST = 65504.0
# Half the width of a 16K picture. No displacement inside one is longer than its diagonal, about 1.15 times that.
REACH = 1.15 * 7680
# A device may round either way: one unit in the last place. Below the normal range the error is absolute.
STEP, TINY = 2.0**-10, 2.0**-24


def half(value):
    return struct.unpack("<e", struct.pack("<e", value))[0]


def layer(rows, inputs, bias=None):
    """Range of each output, and the largest partial sum of any order."""
    ranges, largest = [], 0.0
    for n, row in enumerate(rows):
        low = high = 0.0
        terms = [(half(w) * a, half(w) * b) for w, (a, b) in zip(row, inputs, strict=True)]
        if bias:
            terms.append((half(bias[n]),) * 2)
        for a, b in terms:
            low += min(a, b, 0.0)
            high += max(a, b, 0.0)
        growth = (1 + STEP) ** (2 * len(terms) + 1)
        slack = 2 * len(terms) * TINY * growth
        low, high = low * growth - slack, high * growth + slack
        largest = max(largest, -low, high)
        ranges.append((low, high))
    return ranges, largest


def relu(ranges):
    return [(0.0, max(high, 0.0)) for _, high in ranges]


def swish(ranges):
    """x / (1 + exp(-x)) has its only minimum, -0.27846..., at -1.278."""
    return [(-0.2786, max(high, 0.0) * (1 + STEP) + TINY) for _, high in ranges]


def peaks_of(inputs, layers):
    """Of a network with rectified hidden layers."""
    peaks, ranges = [], inputs
    for i, (rows, bias) in enumerate(layers):
        ranges, peak = layer(rows, ranges, bias)
        peaks.append(peak)
        if i + 1 < len(layers):
            ranges = relu(ranges)
    return peaks


def padded(values, start, outputs, columns):
    return [[values[start + 32 * row + col] for col in columns] for row in range(outputs)]


def motion_layers(values):
    first = padded(values, 0, 16, range(32))
    second = padded(values, 1024, 16, range(16))
    return [(first, None), (second, None), (padded(values, 2048, 32, range(16)), None)]


def confidence_layers(values):
    first = padded(values, 3072, 16, (*range(20), *range(28, 32)))
    second = padded(values, 4096, 16, range(16))
    return [(first, None), (second, None), (padded(values, 5120, 4, range(16)), None)]


def motion_inputs(reach):
    """`reach` is the longest displacement in texels of the half-size picture."""
    luma = 255 / 32
    candidate = [(-reach / 32, reach / 32)] * 2 + [(-luma, luma)] * 4
    return candidate * 4 + [(-1.0, 1.0)] * 2 + [(-0.5, 0.5)] * 2 + [(-luma, luma)] * 4


def confidence_inputs(reach):
    # The correction adds at most two texels, and half precision rounds the sum.
    move = (reach + 2) * (1 + STEP) / 32
    luma = 255 / 32
    length = 8 * 32 * move / 256
    trust, match, still = [(0.0, 2.0)] * 4, [(0.0, luma)] * 4, [(0.0, luma)] * 4
    return [(-move, move)] * 8 + trust + match + still + [(-1.0, 1.0)] * 2 + [(0.0, length), (1.0, 1.0)]


def hud_layers(values):
    """The order that scripts/sleet_hud.py emits: biases, then kernel, input, output."""
    values, layers = iter(values), []
    for kernel, inputs, outputs in ((4, 6, 16), (3, 16, 16), (3, 16, 16), (1, 16, 32)):
        bias = [next(values) for _ in range(outputs)]
        columns = [[next(values) for _ in range(outputs)] for _ in range(kernel * kernel * inputs)]
        layers.append(([list(row) for row in zip(*columns)], bias))
    if next(values, None) is not None:
        sys.exit("check-flow-bounds: unexpected HUD coefficients")
    return layers


def hud_peaks(layers, picture):
    # Every hidden channel appears once per kernel position.
    low, high = picture
    inputs = [(low - 0.4, high - 0.4)] * len(layers[0][0][0])
    peaks = []
    for i, (rows, bias) in enumerate(layers):
        ranges, peak = layer(rows, inputs, bias)
        peaks.append(peak)
        if i + 1 < len(layers):
            ranges = swish(ranges)
            repeat = len(layers[i + 1][0][0]) // len(ranges)
            inputs = ranges * repeat
    return peaks


def main():
    flow = [v for v, in struct.iter_unpack("<f", (SLEET / "sleet.f32").read_bytes())]
    hud = hud_layers([v for v, in struct.iter_unpack("<f", (SLEET / "hud.f32").read_bytes())])
    if any(not math.isfinite(v) for v in flow) or len(flow) != 6 * 1024:
        sys.exit("check-flow-bounds: unexpected motion coefficients")
    failed = False
    networks = {
        "motion": peaks_of(motion_inputs(REACH), motion_layers(flow)),
        "confidence": peaks_of(confidence_inputs(REACH), confidence_layers(flow)),
        "HUD in SDR": hud_peaks(hud, (0.0, 1.0)),
        "HUD in HDR": hud_peaks(hud, (-1.0, 1.0)),
    }
    for name, peaks in networks.items():
        ok = max(peaks) <= LARGEST
        failed |= not ok
        print(f"{'ok  ' if ok else 'FAIL'} {name}: layers stay within {', '.join(f'{p:.0f}' for p in peaks)}")
    sys.exit(failed)


if __name__ == "__main__":
    main()

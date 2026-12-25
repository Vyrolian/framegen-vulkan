// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
// Drive the reference controllers with the rows on standard input.
#include "swapchain/low_latency.hpp"
#include <cstdio>
using namespace fgvk::layer;
using ns = std::chrono::nanoseconds;
using At = std::chrono::steady_clock::time_point;

int main() {
    char kind;
    long long a, b, c, d, e;
    LowLatencyRelease release;
    GpuReleasePredictor predictor{ns{16666667}};
    while (std::scanf(" %c %lld %lld %lld %lld %lld", &kind, &a, &b, &c, &d, &e) == 6) {
        long long out = 0;
        switch (kind) {
        case 'r': out = release.update(a, ns{b}, ns{c}).count(); break;
        case 'e': predictor.observeBatchEnd(a, At{ns{b}}, ns{c}); break;
        case 'a': predictor.observeArrival(a, At{ns{b}}, At{ns{c}}, ns{d}, e); break;
        case 'p': {
            const auto at = predictor.release(a);
            out = at ? at->time_since_epoch().count() : -1;
        }
        }
        std::printf("%lld\n", out);
    }
}

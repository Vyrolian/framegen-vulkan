// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
#include "swapchain/deferred_present.hpp"

using Worker = fgvk::layer::DeferredPresent;
using Clock = Worker::Clock;
using Ns = std::chrono::nanoseconds;

int main() {
    // Every combination of ordinary and late starts through four generated
    // outputs. Retain both the original plan and the worker's moved slot.
    for (const Ns step : {Ns{8'000'000}, Ns{5'952'381}}) {
        const Ns delays[]{Ns{0}, step / 2, step / 2 + Ns{1}, 2 * step};
        for (unsigned pattern = 0; pattern < 256; ++pattern) {
            auto scheduled = Clock::time_point{};
            std::cout << step.count();
            for (unsigned i = 0; i < 4; ++i) {
                const auto started = scheduled + delays[(pattern >> (2 * i)) & 3];
                const auto requested = Clock::time_point{} + i * step;
                scheduled = std::max(
                    Worker::nextOutputDeadline(requested + step, requested, started),
                    Worker::copyTailFloor(scheduled, started, step));
                std::cout << ' ' << started.time_since_epoch().count()
                          << ' ' << scheduled.time_since_epoch().count();
            }
            std::cout << '\n';
        }
    }
}

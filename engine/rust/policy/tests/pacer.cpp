// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
// Replay a synthetic application present through the reference CPU policy.
// All input and output times are monotonic nanoseconds.
#include "swapchain/real_frame_pacer.hpp"
#include <iostream>

using Pacer = fgvk::layer::RealFramePacer;
using namespace std::chrono;

int main() {
    Pacer p;
    int route;
    uint64_t now, delay, capPeriod;
    size_t count;
    double hz;
    bool reset, preserve;
    while (std::cin >> reset >> now >> route >> count >> hz >> preserve >> delay >> capPeriod) {
        if (reset)
            p.reset();
        const auto arrival = Pacer::TimePoint{nanoseconds{now}};
        const auto ready = arrival + nanoseconds{delay};
        const auto deadline = p.schedule(arrival, hz, preserve);
        p.observeSource(arrival, route != 0, count, route != 0);
        std::cout << deadline.time_since_epoch().count() << ' ' << p.lastLateness().count()
                  << ' ' << p.learnedSourcePeriod().count();
        std::optional<Pacer::OutputBatch> batch;
        switch (route) {
        case 0: p.resetOutputs(); break;
        case 1: batch = p.scheduleReleasedOutputs(ready, nanoseconds{capPeriod}, count, true); break;
        case 2: batch = p.scheduleOutputs(ready, deadline, hz * count, count, false, true); break;
        default: return 1;
        }
        if (batch) {
            for (size_t i = 0; i < batch->count; ++i)
                std::cout << ' ' << batch->at(i).time_since_epoch().count();
            p.completeOutputBatch(batch->at(count - 1) + nanoseconds{200'000}, nanoseconds{0});
        }
        std::cout << '\n';
    }
    return std::cin.eof() ? 0 : 2;
}

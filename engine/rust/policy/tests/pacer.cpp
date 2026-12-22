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
    int observation, route;
    uint64_t now, delay, capPeriod, wait, join, completion, drift, shift;
    size_t count;
    double hz, rate;
    bool reset, preserve, jit;
    while (std::cin >> reset >> now >> observation >> count >> hz >> preserve
           >> route >> rate >> delay >> capPeriod >> jit >> wait >> join
           >> completion >> drift >> shift) {
        if (reset)
            p.reset();
        const auto arrival = Pacer::TimePoint{nanoseconds{now}};
        const auto ready = arrival + nanoseconds{delay};
        const auto deadline = p.schedule(arrival, hz, preserve);
        p.recordAcquireWait(nanoseconds{join});
        p.recordCompletionPacingWait(nanoseconds{completion});
        p.observeSource(arrival, observation != 0, count, observation == 2);
        std::cout << deadline.time_since_epoch().count() << ' ' << p.lastLateness().count()
                  << ' ' << p.learnedSourcePeriod().count()
                  << ' ' << p.sourceReadinessBudget(ready, count, false).count()
                  << ' ' << p.sourceReadinessBudget(ready, count, true).count();
        std::optional<Pacer::OutputBatch> batch;
        switch (route) {
        case 0: p.resetOutputs(); break;
        case 1:
        case 2: batch = p.scheduleReadyOutputs(ready, count, route == 2, jit); break;
        case 3: batch = p.scheduleReleasedOutputs(ready, nanoseconds{capPeriod}, count, jit); break;
        case 4:
        case 5:
        case 6: batch = p.scheduleOutputs(ready, deadline, rate, count, route == 6, route == 5); break;
        default: return 1;
        }
        if (batch) {
            std::cout << ' ' << batch->interval.count();
            for (size_t i = 0; i < batch->count; ++i)
                std::cout << ' ' << batch->at(i).time_since_epoch().count();
            p.completeOutputBatch(batch->at(count - 1) + nanoseconds{drift}, nanoseconds{shift});
        }
        p.recordOutputWait(nanoseconds{wait}, route == 2 || route == 3 || route == 5, batch.has_value());
        std::cout << '\n';
    }
    return std::cin.eof() ? 0 : 2;
}

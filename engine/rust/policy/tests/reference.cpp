// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
// Portable comparison only. Emit inputs alongside the reference outputs so
// the Rust test does not need its own copy of the case generator.
#include "generated_frame_plan.hpp"
#include "swapchain/ordered_acquire_recovery.hpp"

#include <bit>
#include <iostream>

using namespace fgvk::layer;

int main() {
    constexpr float custom[] = {0.03F, 0.2F, 0.76F, 0.91F};
    for (size_t count = 0; count <= GeneratedFramePlan::capacity; ++count) {
        for (bool explicitPlan : {false, true}) {
            const auto plan = explicitPlan
                ? GeneratedFramePlan::fromTimestamps(std::span{custom}.first(count))
                : GeneratedFramePlan::evenlySpaced(count);
            std::cout << "plan " << count << ' ' << explicitPlan;
            for (float t : scheduleAdmittedGeneratedFrames(plan, count))
                std::cout << ' ' << std::bit_cast<uint32_t>(t);
            std::cout << '\n';
        }
    }

    OrderedAcquireRecovery recovery;
    OrderedAcquireRecovery::TimePoint now{};
    for (int attempt = 0; attempt < 10; ++attempt) {
        const auto delay = attempt == 0 || attempt == 9
            ? recovery.observe(now, true).retryDelay
            : recovery.reportNonblockingProbeUnavailable(now).retryDelay;
        now += delay;
        const auto before = recovery.beforePresent(now - std::chrono::nanoseconds{1});
        const auto at = recovery.beforePresent(now);
        const auto pending = recovery.beforePresent(now);
        std::cout << "retry " << std::chrono::duration_cast<std::chrono::nanoseconds>(delay).count()
                  << ' ' << before.bypassGeneration << ' ' << at.beginHistoryWarmup
                  << ' ' << pending.limitGeneratedFrames << '\n';
        if (attempt == 8)
            static_cast<void>(recovery.observe(now, false));
    }
}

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
            for (size_t admitted = 0; admitted <= count; ++admitted) {
                std::cout << "plan " << count << ' ' << explicitPlan << ' ' << admitted;
                for (float t : scheduleAdmittedGeneratedFrames(plan, admitted))
                    std::cout << ' ' << std::bit_cast<uint32_t>(t);
                std::cout << '\n';
            }
        }
    }

    for (uint32_t minimum : {1, 3, 5}) {
        for (size_t returned = 0; returned <= 10; ++returned) {
            for (size_t count = 1; count <= 4; ++count) {
                for (int configured : {-1, 0, 1, 49'999'999, 50'000'000, 90'000'000}) {
                    const auto limit = configured < 0 ? std::nullopt : std::optional<uint64_t>{configured};
                    const auto budget = orderedGeneratedBatchAcquireBudget(minimum, returned, count, limit);
                    const bool early = orderedGeneratedBatchCanPrepareBeforeCap(
                        minimum, returned, count, false);
                    const bool poll = orderedGeneratedBatchNeedsNonblockingAdmission(
                        minimum, returned, count);
                    const auto probe = orderedGeneratedBatchAcquireBudget(
                        minimum, returned, 1, limit);
                    for (int elapsed : {0, 1, 49'999'999, 50'000'000, 100'000'000}) {
                        const auto left = remainingGeneratedImageAcquireBudget(budget, elapsed);
                        const int64_t timeout = orderedGeneratedImageAcquireTimeout(std::nullopt, left);
                        std::cout << "pool " << minimum << ' ' << returned << ' ' << count << ' '
                                  << configured << ' ' << elapsed << ' ' << early << ' ' << poll << ' '
                                  << (left == 0 ? -1 : timeout) << ' '
                                  << orderedRecoveryAcquireTimeout(std::nullopt, probe) << '\n';
                    }
                }
            }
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

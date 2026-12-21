/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "swapchain/fixed_refresh_budget.hpp"
#include "swapchain/image_admission.hpp"
#include "swapchain/ordered_acquire_recovery.hpp"
#include "swapchain/ordered_present_timeline.hpp"
#include "swapchain/real_frame_pacer.hpp"

#include <cstddef>
#include <cstdint>
#include <string_view>

namespace fgvk::layer {

    /// Frames of temporal history that must be rebuilt before generated
    /// output resumes after a warm-up request.
    inline constexpr size_t historyWarmupFrameCount = 3;

    /// Ordinary readiness checks preserve progress. A new interruption must
    /// discard partial pre-interruption history and start a complete warm-up.
    [[nodiscard]] constexpr size_t historyWarmupFramesAfterRequest(
            const size_t remaining, const size_t required,
            const bool restart) noexcept {
        return restart || remaining == 0 ? required : remaining;
    }

    /// framegen-vulkan's current presentation transport owns one swapchain per lower
    /// submit/present sequence. A Vulkan present batch supplies its binary
    /// waits and per-swapchain pNext arrays once for the whole batch, so it
    /// cannot be decomposed safely until an explicit fan-out transport owns
    /// those semantics.
    [[nodiscard]] constexpr bool shouldRejectManagedMultiSwapchainPresent(
            const uint32_t swapchainCount,
            const bool containsManagedFgvkContext) noexcept {
        return swapchainCount > 1 && containsManagedFgvkContext;
    }

    [[nodiscard]] inline bool environmentFlagEnabled(const char* value) {
        if (!value)
            return false;
        const std::string_view flag(value);
        return flag == "1" || flag == "true" ||
            flag == "yes" || flag == "on";
    }
}

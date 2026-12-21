/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include <cstdint>
#include <optional>
#include <vulkan/vulkan_core.h>

namespace fgvk::layer {
    // A lower image count is worth retrying only when the layer raised it.
    [[nodiscard]] inline bool shouldRetrySwapchainWithApplicationMinimum(
            const VkResult result, const uint32_t requestedMinImages,
            const uint32_t provisionedMinImages) noexcept {
        return result != VK_SUCCESS && requestedMinImages < provisionedMinImages;
    }

    // Restore the application count before dropping any layer-owned timing flags.
    enum class LowerCreateAttempt : uint8_t { AsBuilt, ApplicationCount, ApplicationCountWithoutOwnedTiming };

    [[nodiscard]] constexpr const char* lowerCreateAttemptName(const LowerCreateAttempt attempt) noexcept {
        switch (attempt) {
        case LowerCreateAttempt::AsBuilt: return "as-built";
        case LowerCreateAttempt::ApplicationCount: return "app-count";
        case LowerCreateAttempt::ApplicationCountWithoutOwnedTiming: return "no-owned-timing";
        }
        return "as-built";
    }

    [[nodiscard]] inline std::optional<LowerCreateAttempt> nextLowerCreateAttempt(
            const LowerCreateAttempt previous, const VkResult result,
            const uint32_t requestedMinImages, const uint32_t provisionedMinImages,
            const bool ownedTimingAddedByFgvk,
            const VkSwapchainKHR oldSwapchain = VK_NULL_HANDLE) noexcept {
        // The first call retires oldSwapchain even on failure. The native
        // window can also remain associated with it, so a null retry is unsafe.
        if (result == VK_SUCCESS || oldSwapchain != VK_NULL_HANDLE)
            return std::nullopt;
        if (previous == LowerCreateAttempt::AsBuilt &&
                shouldRetrySwapchainWithApplicationMinimum(result, requestedMinImages, provisionedMinImages))
            return LowerCreateAttempt::ApplicationCount;
        if (previous != LowerCreateAttempt::ApplicationCountWithoutOwnedTiming && ownedTimingAddedByFgvk)
            return LowerCreateAttempt::ApplicationCountWithoutOwnedTiming;
        return std::nullopt;
    }

    struct SwapchainTiming {
        bool enabled{};
        uint32_t targetStage{};
        VkSwapchainCreateFlagsKHR addedFlags{};
        bool addedTiming{};
    };

    struct LowerCreateResult {
        VkResult status;
        VkSwapchainKHR predecessor;
    };

    // Each attempt starts with the negotiated driver request. The callback can attach
    // a retained predecessor, which rules out another attempt even on failure.
    template<typename Create>
    [[nodiscard]] LowerCreateResult runLowerCreateAttempts(uint32_t requestedMinImages,
            VkSwapchainCreateInfoKHR& negotiated, const VkSwapchainCreateInfoKHR& driver,
            SwapchainTiming& timing, Create&& create) {
        auto step = LowerCreateAttempt::AsBuilt;
        for (;;) {
            auto attempt = driver;
            if (step != LowerCreateAttempt::AsBuilt)
                attempt.minImageCount = requestedMinImages;
            if (step == LowerCreateAttempt::ApplicationCountWithoutOwnedTiming)
                attempt.flags &= ~timing.addedFlags;

            const auto result = create(step, attempt);
            if (result == VK_SUCCESS) {
                if (step != LowerCreateAttempt::AsBuilt)
                    negotiated.minImageCount = attempt.minImageCount;
                if (step == LowerCreateAttempt::ApplicationCountWithoutOwnedTiming)
                    timing = {};
                return {result, attempt.oldSwapchain};
            }
            const auto next = nextLowerCreateAttempt(step, result, requestedMinImages,
                negotiated.minImageCount, timing.addedTiming, attempt.oldSwapchain);
            if (!next) return {result, attempt.oldSwapchain};
            step = *next;
        }
    }
}

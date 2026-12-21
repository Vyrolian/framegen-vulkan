/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "generated_frame_plan.hpp"

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <optional>

namespace fgvk::layer {
    /// The real frame already belongs to the application's minimum. Ordered
    /// delivery acquires and presents generated images one at a time, so a
    /// complete generated batch does not require another unused relief image.
    /// Only an undersized pool needs opportunistic admission before backend
    /// work. A pool that just fits uses the bounded acquire budget below.
    [[nodiscard]] inline bool orderedGeneratedBatchNeedsNonblockingAdmission(
            const uint32_t requestedMinImages,
            const size_t returnedImages,
            const size_t requestedGeneratedFrames) noexcept {
        if (requestedGeneratedFrames == 0)
            return false;
        if (returnedImages < requestedMinImages)
            return true;
        return returnedImages - requestedMinImages <
            requestedGeneratedFrames;
    }

    /// Moving preparation into source-cap slack must not move a zero-wait
    /// admission attempt ahead of the image-release opportunity it previously
    /// had. Check the active policy's full capacity because planning can
    /// qualify a higher generated count after this decision.
    [[nodiscard]] inline bool orderedGeneratedBatchCanPrepareBeforeCap(
            const uint32_t requestedMinImages,
            const size_t returnedImages,
            const size_t maximumGeneratedFrames,
            const bool admissionUnderPressure) noexcept {
        return maximumGeneratedFrames > 0 && !admissionUnderPressure &&
            !orderedGeneratedBatchNeedsNonblockingAdmission(
                requestedMinImages, returnedImages, maximumGeneratedFrames);
    }

    /// Without a relief image, FIFO may need to release an earlier present
    /// before the next output can be acquired. Allow that progress, but never
    /// introduce an unbounded wait on this path, even for standalone launches.
    /// Preserve smaller user ceilings and share the budget across the batch;
    /// the existing per-image deadline and recovery still apply.
    [[nodiscard]] inline std::optional<uint64_t>
    orderedGeneratedBatchAcquireBudget(
            const uint32_t requestedMinImages,
            const size_t returnedImages,
            const size_t requestedGeneratedFrames,
            const std::optional<uint64_t> configuredBudget) noexcept {
        if (requestedGeneratedFrames == 0 ||
                returnedImages < requestedMinImages ||
                returnedImages - requestedMinImages != requestedGeneratedFrames)
            return configuredBudget;
        constexpr uint64_t maximumBatchBudget = 50'000'000;
        return std::min(configuredBudget.value_or(maximumBatchBudget),
            maximumBatchBudget);
    }


    /// Ordered SDR owns one configured acquire-wait budget per application
    /// present, not one full wait for every generated image. Returning zero
    /// means the caller must stop acquiring and retain the real frame; it must
    /// not issue another zero-timeout acquire on the ordered path.
    [[nodiscard]] inline std::optional<uint64_t>
    remainingGeneratedImageAcquireBudget(
            const std::optional<uint64_t> configuredBudget,
            const uint64_t consumedNanoseconds) {
        if (!configuredBudget)
            return std::nullopt;
        if (consumedNanoseconds >= *configuredBudget)
            return 0;
        return *configuredBudget - consumedNanoseconds;
    }

    /// A recovery probe owns one image. An explicit configured acquire budget
    /// remains authoritative; otherwise one confirmed display period bounds
    /// the retry. Without either contract the retry stays nonblocking instead
    /// of guessing a device-independent timeout.
    [[nodiscard]] inline uint64_t orderedRecoveryAcquireTimeout(
            const std::optional<uint32_t> refreshHz,
            const std::optional<uint64_t> configuredTimeout) {
        if (configuredTimeout)
            return *configuredTimeout;
        if (!refreshHz || *refreshHz == 0)
            return 0;

        constexpr uint64_t nanosecondsPerSecond = 1'000'000'000;
        return (nanosecondsPerSecond + *refreshHz - 1) / *refreshHz;
    }

    /// Recovery can probe only when the current policy requests generated work.
    /// A display-budget real-only frame is not a failed acquisition
    /// and must leave the pending probe available for the next eligible frame.
    [[nodiscard]] constexpr bool orderedAcquireProbeEligible(
            const bool probeRequested, const bool historyWarmupActive,
            const size_t requestedGeneratedFrames) noexcept {
        return probeRequested && !historyWarmupActive &&
            requestedGeneratedFrames > 0;
    }

    /// Once a lower-swapchain image has been acquired, transport ownership is
    /// independent of HDR classification. A caught backend failure must retire
    /// every owned image before the application's original image can be
    /// presented natively.
    [[nodiscard]] inline bool preacquiredImagesRequireRetirement(
            const bool generatedImagesPreacquired,
            const size_t admittedGeneratedFrameCount) {
        return generatedImagesPreacquired && admittedGeneratedFrameCount > 0;
    }

    /// BH3: a detached ready batch starts at its own readiness when low_latency's just-in-time start
    /// or batch_hold asks for it. A synchronous batch never does. Passed to RealFramePacer::scheduleReadyOutputs.
    [[nodiscard]] inline bool detachedReadyBatchJustInTime(
            const bool detachedOutput, const bool lowLatencyJustInTime, const bool batchHold) {
        return detachedOutput && (lowLatencyJustInTime || batchHold);
    }

    struct GeneratedImageAdmissionRecovery {
        bool resumed{false};
        size_t missedAttempts{0};
        size_t bypassedFrames{0};
        size_t stableBatches{0};
        size_t requiredStableBatches{0};
    };

    /// A successful generated batch presents every generated image plus the
    /// application's real image. Require enough consecutive full batches to
    /// account for one complete lower-swapchain turnover before re-arming a
    /// bounded acquire. This is derived from owned WSI capacity rather than a
    /// refresh-rate, source-rate, or device-specific timer.
    [[nodiscard]] constexpr size_t
    generatedImageAdmissionRecoveryBatches(
            const size_t swapchainImages,
            const size_t requestedGeneratedFrames) noexcept {
        if (swapchainImages == 0 || requestedGeneratedFrames == 0)
            return 1;
        const size_t imagesPresentedPerBatch = requestedGeneratedFrames + 1;
        return std::max<size_t>(
            1,
            (swapchainImages + imagesPresentedPerBatch - 1) /
                imagesPresentedPerBatch
        );
    }

    /// Tracks temporary generated-swapchain pressure without turning it into
    /// an engine or temporal-history failure. Headroom-tight
    /// ordered SDR admission are nonblocking; this state exists only to
    /// aggregate diagnostics and report the eventual recovery.
    class GeneratedImageAdmission {
    public:
        [[nodiscard]] bool underPressure() const {
            return this->pressure;
        }

        /// Record an unavailable image. Returns true for the first miss and
        /// then at power-of-two intervals, allowing diagnostics to remain
        /// useful without synchronously logging every real frame.
        [[nodiscard]] bool reportUnavailable() {
            if (!this->pressure) {
                this->pressure = true;
                this->missedAttempts = 1;
                this->bypassedFrames = 0;
                this->stableBatches = 0;
                return true;
            }

            this->missedAttempts++;
            this->stableBatches = 0;
            return (this->missedAttempts & (this->missedAttempts - 1)) == 0;
        }

        void reportBypassedFrame() {
            if (this->pressure)
                this->bypassedFrames++;
        }

        [[nodiscard]] GeneratedImageAdmissionRecovery reportAvailable(
                const size_t requiredStableBatches = 1) {
            if (!this->pressure)
                return {};
            this->stableBatches++;
            const size_t required = std::max<size_t>(
                1, requiredStableBatches
            );
            const GeneratedImageAdmissionRecovery recovery{
                .resumed = this->stableBatches >= required,
                .missedAttempts = this->missedAttempts,
                .bypassedFrames = this->bypassedFrames,
                .stableBatches = this->stableBatches,
                .requiredStableBatches = required,
            };
            if (recovery.resumed)
                this->reset();
            return recovery;
        }

        void reset() {
            this->pressure = false;
            this->missedAttempts = 0;
            this->bypassedFrames = 0;
            this->stableBatches = 0;
        }

    private:
        bool pressure{false};
        size_t missedAttempts{0};
        size_t bypassedFrames{0};
        size_t stableBatches{0};
    };
}

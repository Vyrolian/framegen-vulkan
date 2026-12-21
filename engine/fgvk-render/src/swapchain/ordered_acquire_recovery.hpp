/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "swapchain/image_admission.hpp"

#include <algorithm>
#include <array>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <optional>

namespace fgvk::layer {
    /// Recovers the ordered SDR transport only from explicit Vulkan acquire
    /// failure. Successful calls are never reclassified from their duration,
    /// FPS, device, resolution, or workload. An explicit menu return or live
    /// generation-policy transition may authorize one recreation if the next
    /// generated-image transport actually fails.
    class OrderedAcquireRecovery {
    public:
        using Clock = std::chrono::steady_clock;
        using TimePoint = Clock::time_point;
        using Duration = Clock::duration;

        struct PresentDecision {
            bool bypassGeneration{false};
            bool beginHistoryWarmup{false};
            // The first generated present after the drain is deliberately a
            // single-image transport probe, never the normal 3x/4x/5x plan.
            bool limitGeneratedFrames{false};
            // A post-failure recovery probe receives one small display-
            // relative timeout instead of a whole multi-image budget.
            bool preacquireGeneratedFrame{false};
            bool boundedAcquireProbe{false};
            size_t bypassedFrames{0};
            size_t consecutiveFailures{0};
            Duration drainDuration{};
        };

        struct Observation {
            bool quarantined{false};
            bool recovered{false};
            bool timedOut{false};
            bool deadlineExceeded{false};
            size_t consecutiveFailures{0};
            size_t bypassedFrames{0};
            Duration retryDelay{};
            Duration recoveryDuration{};
        };

        struct NonblockingMissObservation {
            bool diagnostic{false};
            bool quarantined{false};
            bool boundedProbeFailed{false};
            size_t consecutiveFailures{0};
            size_t bypassedFrames{0};
            Duration retryDelay{};
            Duration recoveryDuration{};
        };

        [[nodiscard]] static constexpr auto maximumRetryDelay() {
            return std::chrono::milliseconds{30000};
        }

        [[nodiscard]] PresentDecision beforePresent(const TimePoint now) {
            if (!this->retryAt) {
                if (this->probePending) {
                    return {
                        .limitGeneratedFrames = true,
                        .preacquireGeneratedFrame = true,
                        .boundedAcquireProbe = true,
                        .consecutiveFailures = this->consecutiveFailures,
                    };
                }
                return {};
            }

            if (now < *this->retryAt) {
                this->bypassedFrames++;
                return {
                    .bypassGeneration = true,
                    .bypassedFrames = this->bypassedFrames,
                    .consecutiveFailures = this->consecutiveFailures,
                    .drainDuration = this->recoveryStartedAt
                        ? now - *this->recoveryStartedAt
                        : Duration{},
                };
            }

            this->retryAt.reset();
            this->probePending = true;
            return {
                .beginHistoryWarmup = true,
                .limitGeneratedFrames = true,
                .preacquireGeneratedFrame = true,
                .boundedAcquireProbe = true,
                .bypassedFrames = this->bypassedFrames,
                .consecutiveFailures = this->consecutiveFailures,
                .drainDuration = this->recoveryStartedAt
                    ? now - *this->recoveryStartedAt
                    : Duration{},
            };
        }

        [[nodiscard]] Observation observe(const TimePoint now,
                const bool timedOut,
                const bool deadlineExceeded = false,
                const bool boundedRecoveryProbe = false) {
            if (timedOut || deadlineExceeded) {
                if (this->transitionRecreationArmed)
                    this->transitionTransportFailed = true;
                return this->beginNativeDrain(
                    now, timedOut, deadlineExceeded
                );
            }

            const bool drainProbeRecovered = this->probePending;
            if (drainProbeRecovered) {
                this->probePending = false;
                this->retryAt.reset();
                this->recoveryStartedAt.reset();
                this->consecutiveFailures = 0;
                this->bypassedFrames = 0;
            }
            if (this->transitionRecreationArmed &&
                    !this->transitionTransportFailed) {
                this->transitionRecreationArmed = false;
            }

            return {
                .recovered = drainProbeRecovered,
                .consecutiveFailures = this->consecutiveFailures,
                .bypassedFrames = this->bypassedFrames,
            };
        }

        [[nodiscard]] bool active() const {
            return this->retryAt.has_value() || this->probePending;
        }

        void armTransitionRecreation() {
            this->transitionRecreationArmed = true;
            this->transitionTransportFailed = false;
        }

        [[nodiscard]] bool transitionRecoveryActive() const {
            return this->transitionRecreationArmed;
        }

        [[nodiscard]] bool signalRecreation() {
            if (!this->transitionRecreationArmed ||
                    !this->transitionTransportFailed ||
                    this->recreationSignaled) {
                return false;
            }
            this->transitionRecreationArmed = false;
            this->transitionTransportFailed = false;
            this->recreationSignaled = true;
            return true;
        }

        /// A bounded post-failure probe miss returns to native backoff;
        /// probePending can therefore never become a permanent real-only
        /// state.
        [[nodiscard]] NonblockingMissObservation
        reportNonblockingProbeUnavailable(
                const TimePoint now) {
            if (this->probePending) {
                this->bypassedFrames++;
                if (this->transitionRecreationArmed)
                    this->transitionTransportFailed = true;
                const auto observation = this->beginNativeDrain(
                    now, true, false
                );
                return {
                    .diagnostic = true,
                    .quarantined = true,
                    .boundedProbeFailed = true,
                    .consecutiveFailures =
                        observation.consecutiveFailures,
                    .bypassedFrames = observation.bypassedFrames,
                    .retryDelay = observation.retryDelay,
                    .recoveryDuration = observation.recoveryDuration,
                };
            }

            // Normal presentation does not call this without a guard or probe.
            // Keep accidental calls observable without creating recovery state.
            this->bypassedFrames++;
            return {
                .diagnostic = true,
                .consecutiveFailures = this->consecutiveFailures,
                .bypassedFrames = this->bypassedFrames,
                .recoveryDuration = this->recoveryStartedAt
                    ? now - *this->recoveryStartedAt
                    : Duration{},
            };
        }

        void pauseForExternalInterruption() {
            // Steam-owned presentation is a discontinuity, not a transport
            // failure. Discard any incomplete retry before the return event
            // arms a fresh one-shot permission.
            this->reset();
        }

        void reset() {
            this->retryAt.reset();
            this->recoveryStartedAt.reset();
            this->probePending = false;
            this->consecutiveFailures = 0;
            this->bypassedFrames = 0;
            this->transitionRecreationArmed = false;
            this->transitionTransportFailed = false;
        }

    private:
        [[nodiscard]] Observation beginNativeDrain(const TimePoint now,
                const bool timedOut, const bool deadlineExceeded) {
            if (!this->recoveryStartedAt)
                this->recoveryStartedAt = now;
            this->consecutiveFailures++;
            const auto delay = retryDelayForFailure(
                this->consecutiveFailures
            );
            this->retryAt = now + delay;
            this->probePending = false;
            return {
                .quarantined = true,
                .timedOut = timedOut,
                .deadlineExceeded = deadlineExceeded,
                .consecutiveFailures = this->consecutiveFailures,
                .bypassedFrames = this->bypassedFrames,
                .retryDelay = delay,
                .recoveryDuration = now - *this->recoveryStartedAt,
            };
        }

        [[nodiscard]] static Duration retryDelayForFailure(
                const size_t failures) {
            constexpr std::array delays{
                std::chrono::milliseconds{250},
                std::chrono::milliseconds{500},
                std::chrono::milliseconds{1000},
                std::chrono::milliseconds{2000},
                std::chrono::milliseconds{5000},
                std::chrono::milliseconds{15000},
                maximumRetryDelay(),
            };
            return delays.at(std::min(failures, delays.size()) - 1);
        }

        std::optional<TimePoint> retryAt;
        std::optional<TimePoint> recoveryStartedAt;
        bool probePending{false};
        size_t consecutiveFailures{0};
        size_t bypassedFrames{0};
        bool transitionRecreationArmed{false};
        bool transitionTransportFailed{false};
        bool recreationSignaled{false};
    };

    /// A generated image is optional, so framegen-vulkan never waits without bound for
    /// one. A hidden or destroyed window can stop FIFO image release
    /// indefinitely, and an unbounded wait on the application's present thread
    /// hangs the game (VKD3D-Proton presents on its D3D12 queue thread).
    inline constexpr uint64_t generatedImageAcquireSafetyTimeoutNs = 100'000'000;

    /// The configured application-present budget is the transport contract.
    /// Do not derive a second per-image failure threshold from refresh rate or
    /// measured duration; the remaining cumulative budget is authoritative.
    [[nodiscard]] inline uint64_t orderedGeneratedImageAcquireTimeout(
            const std::optional<uint32_t>,
            const std::optional<uint64_t> remainingBudget) {
        return remainingBudget.value_or(generatedImageAcquireSafetyTimeoutNs);
    }
}

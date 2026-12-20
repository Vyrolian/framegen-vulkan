/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include <algorithm>
#include <chrono>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <optional>

namespace fgvk::layer {
    /// Normally suppress synthetic frames that exceed confirmed refresh.
    /// A caller may instead request the full multiplier (fullMultiplierCadence)
    /// when ordered FIFO owns real-frame pacing, including under VRR; the Fixed
    /// presentation path never does.
    class FixedRefreshBudget {
    public:
        using TimePoint = std::chrono::steady_clock::time_point;

        [[nodiscard]] size_t plan(const TimePoint now,
                const std::optional<uint32_t> refreshHz,
                const size_t maximumGeneratedFrames,
                const bool fullMultiplierCadence = false) {
            if (!refreshHz || *refreshHz == 0 || maximumGeneratedFrames == 0) {
                this->lastRealFrame = now;
                return maximumGeneratedFrames;
            }
            if (!this->lastRealFrame) {
                this->lastRealFrame = now;
                return 0;
            }

            const double rawInterval = std::chrono::duration<double>(
                now - *this->lastRealFrame
            ).count();
            this->lastRealFrame = now;
            if (rawInterval <= 0.0 || rawInterval > 0.25) {
                this->smoothedIntervalSeconds = 0.0;
                this->outputCredit = 0.0;
                return 0;
            }
            if (this->smoothedIntervalSeconds == 0.0)
                this->smoothedIntervalSeconds = rawInterval;
            else
                this->smoothedIntervalSeconds =
                    this->smoothedIntervalSeconds * 0.75 + rawInterval * 0.25;

            // Retain both sides of timestamp jitter. Clipping late intervals
            // at the multiplier while charging every early interval slowly
            // drains the budget even when the average source rate fits exactly.
            const double desiredOutputs = std::max(
                this->smoothedIntervalSeconds * static_cast<double>(*refreshHz),
                1.0
            );
            this->outputCredit += desiredOutputs;
            const size_t requestedOutputs = std::max<size_t>(
                1, static_cast<size_t>(std::floor(this->outputCredit + 1e-9))
            );
            const size_t generated = std::min(
                requestedOutputs - 1, maximumGeneratedFrames
            );
            this->outputCredit -= static_cast<double>(generated + 1);
            if (this->outputCredit < 0.0)
                this->outputCredit = 0.0;
            // Carry at most one output of timing credit, never a backlog from
            // a slow source. It can absorb jitter without authorizing an
            // extended overshoot when the source accelerates.
            this->outputCredit = std::min(this->outputCredit, 1.0);
            // Keep the display budget warm for a later policy change, but
            // retain full Fixed output under ordered FIFO pacing.
            return fullMultiplierCadence ? maximumGeneratedFrames : generated;
        }

        void reset() {
            this->lastRealFrame.reset();
            this->smoothedIntervalSeconds = 0.0;
            this->outputCredit = 0.0;
        }

    private:
        std::optional<TimePoint> lastRealFrame;
        double smoothedIntervalSeconds{0.0};
        double outputCredit{0.0};
    };
}

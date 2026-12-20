/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "generated_frame_plan.hpp"

#include <algorithm>
#include <array>
#include <chrono>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <optional>

namespace fgvk::layer {
    /// Spaces ordered compositor commits without a lower Wayland FIFO wait.
    /// The isolated bridge learns readiness from its own compositor feedback,
    /// never from source-frame intervals (which include application waits).
    /// Legacy WSI, without queue-stage observations, retains its fixed batch lead.
    /// Deadlines remain ordered across changes and submission stays bounded.
    class OrderedPresentTimeline {
    public:
        using Clock = std::chrono::steady_clock;
        using TimePoint = Clock::time_point;
        struct Slot {
            TimePoint submitAt;
            TimePoint presentAt;
        };

        /// Clock changes invalidate learned work without moving output targets.
        void invalidateReadiness() { this->resetReadiness(); }

        /// A lost feedback transport returns to the fixed legacy lead. Clearing
        /// samples alone would retain observed-mode startup lead indefinitely.
        void useUnobservedTiming() {
            this->resetReadiness();
            this->lastBatchSerial.reset();
            this->lastBatchAt.reset();
        }

        [[nodiscard]] static bool validRate(const double fps) noexcept {
            return std::isfinite(fps) && fps >= 1.0 && fps <= 1000.0;
        }

        /// Identify one generated batch. A pause retires old feedback and
        /// primes recovery once; native history warm-up must not prime a
        /// second startup delay when the known generated batch resumes.
        void observeSourceBatch(const TimePoint now, const uint64_t serial) {
            if (this->lastBatchSerial == serial)
                return;
            if (this->lastBatchAt) {
                if (now <= *this->lastBatchAt)
                    this->resetReadiness();
                else if (now - *this->lastBatchAt > std::chrono::seconds(1)) {
                    this->clearPending();
                    if (!this->primeRecovery) {
                        this->recoveryReadiness = this->readinessCount
                            ? std::optional{*std::max_element(this->readiness.begin(),
                                this->readiness.begin() + this->readinessCount)}
                            : std::nullopt;
                    }
                    this->primeRecovery = true;
                }
            }
            this->lastBatchSerial = serial;
            this->lastBatchAt = now;
            this->batchIndex = (this->batchIndex + 1) % this->pending.size();
            // V2 reports individual drops, possibly before earlier outputs.
            // Retire forgotten entries individually when the bounded ring wraps.
            const auto& expired = this->pending[this->batchIndex];
            if (expired.staged)
                this->completedOutputs += expired.count - expired.acknowledged;
            this->pending[this->batchIndex] = {};
            this->queuedOutputs = this->submittedOutputs - this->completedOutputs;
        }

        /// Record only this owner's protocol IDs, after submission backpressure.
        /// Fixed storage also bounds sessions with absent/dropped feedback.
        void submitted(const uint32_t id, const TimePoint desired,
                const TimePoint submittedAt) {
            this->recordSubmission(id, desired, submittedAt, false);
        }

        /// Timing-v2 serials identify this swapchain's outputs without a
        /// wrapping 32-bit namespace or legacy broadcast feedback.
        void submittedTiming(const uint64_t serial, const TimePoint desired,
                const TimePoint submittedAt) {
            this->recordSubmission(serial, desired, submittedAt, true);
        }

        /// Queue completion is observed before the compositor's requested-time
        /// hold. Learn only that stage, not latch/feedback latency or a nominal
        /// FIFO duration. Zero queueEnd includes explicit drops and unavailable
        /// timestamps: acknowledge the output without learning fabricated work.
        void feedbackTiming(const uint64_t serial, const TimePoint queueEnd,
                const TimePoint receivedAt) {
            for (auto& batch : this->pending) {
                const auto index = serial - batch.firstId;
                if (!batch.staged || index >= batch.count || batch.received[index])
                    continue;
                batch.received[index] = true;
                ++batch.acknowledged;
                ++this->completedOutputs;
                const auto submittedAt = batch.outputSubmittedAt[index];
                if (batch.observed || queueEnd <= TimePoint{} ||
                        queueEnd < submittedAt || queueEnd > receivedAt ||
                        queueEnd - submittedAt > maximumReadiness)
                    return;
                batch.observed = true;
                this->recordReadiness(queueEnd - submittedAt);
                return;
            }
        }

    private:
        void recordSubmission(const uint64_t id, const TimePoint desired,
                const TimePoint submittedAt, const bool staged) {
            if (!this->lastBatchSerial || !this->generationEnabled)
                return;
            auto& batch = this->pending[this->batchIndex];
            if (batch.count == batch.desired.size())
                return;
            if (batch.count == 0) {
                batch.firstId = id;
                batch.staged = staged;
                batch.firstSubmission = this->submittedOutputs + 1;
                batch.lead = this->scheduledLead;
                batch.refreshPeriod = this->scheduledRefreshPeriod;
                // FIFO eligibility can include slots belonging to earlier
                // batches. Those slots already constrain the next deadline;
                // they are not additional GPU work for this batch.
                batch.queuedDuration = this->scheduledInterval * static_cast<int64_t>(
                    std::min<uint64_t>(this->submittedOutputs - this->completedOutputs,
                        GeneratedFramePlan::capacity + 1));
                batch.submittedAt = submittedAt;
            } else if (staged != batch.staged || id != (staged
                    ? batch.firstId + batch.count
                    : static_cast<uint32_t>(batch.firstId + batch.count))) {
                return;
            }
            batch.outputSubmittedAt[batch.count] = submittedAt;
            batch.desired[batch.count++] = desired;
            ++this->submittedOutputs;
        }

        void recordReadiness(const Clock::duration sample) {
            this->readiness[this->readinessIndex] = sample;
            this->readinessIndex = (this->readinessIndex + 1) % this->readiness.size();
            this->readinessCount = std::min(this->readinessCount + 1,
                this->readiness.size());
        }

    public:

        /// The compositor reports when a ready output was first eligible to latch,
        /// separately from the requested hold. Correct the lead
        /// by that difference: using submission-to-feedback elapsed time would
        /// count our already queued output spacing as new GPU work.
        /// Use the first feedback received for each batch. If an earlier output
        /// was dropped, a later output still supplies readiness evidence for
        /// the batch's first deadline; later outputs cannot shrink its budget.
        void feedback(const uint32_t id, const TimePoint desired,
                const TimePoint earliest, const Clock::duration margin = {}) {
            for (auto& batch : this->pending) {
                const auto index = static_cast<uint32_t>(id - batch.firstId);
                if (batch.staged || index >= batch.count || batch.desired[index] != desired)
                    continue;
                // Completion is acknowledged at the compositor latch, which
                // can precede the predicted display timestamp. Every matched
                // output advances completion, even after this batch supplied
                // its readiness sample or if optional readiness is absent.
                // An acknowledged ordered output retires its prefix, including
                // dropped outputs. Use owned ordinals, not wrapping protocol IDs
                // or the future display timestamp, to measure queue depth.
                this->completedOutputs = std::max(this->completedOutputs,
                    batch.firstSubmission + index);
                if (margin < Clock::duration::zero() || earliest <= TimePoint{} ||
                        margin >= earliest.time_since_epoch())
                    return;
                const auto readyAt = earliest - margin;
                if (batch.observed || readyAt < batch.submittedAt ||
                        readyAt - batch.submittedAt > maximumReadiness)
                    return;
                batch.observed = true;
                // Preserve half the latch-to-refresh room for dispatch jitter.
                // The full margin can ratchet deadlines into another refresh.
                // Queued GPU work has its separate bounded reserve below.
                const auto allowance = std::min(margin, batch.refreshPeriod) / 2;
                const auto reservedSpacing = std::max(Clock::duration::zero(),
                    batch.desired[0] - batch.submittedAt - batch.lead);
                const auto queuedHold = std::max(Clock::duration::zero(),
                    batch.queuedDuration - reservedSpacing);
                const auto sample = std::max(Clock::duration::zero(),
                    batch.lead + (readyAt - batch.desired[0]) + allowance - queuedHold);
                if (sample > maximumReadiness)
                    return;
                this->recordReadiness(sample);
                return;
            }
        }

        [[nodiscard]] std::optional<Slot> schedule(const TimePoint now,
                const double outputFps, const double refreshFps,
                const size_t outputBatchSize = 1,
                const bool generationEnabled = true,
                const std::optional<TimePoint> sourceDeadline = std::nullopt) {
            if (!validRate(outputFps) || !validRate(refreshFps) ||
                    outputBatchSize == 0 ||
                    outputBatchSize > GeneratedFramePlan::capacity + 1)
                return std::nullopt;
            // Warm-up can learn native-only readiness before generation starts.
            // Prime once when a larger admitted batch first appears. Retain the
            // high-water mark across Fractional small/large alternation so it
            // cannot repeatedly impose startup latency.
            if (this->lastBatchSerial && generationEnabled &&
                    outputBatchSize > this->readinessBatchCapacity) {
                this->resetReadiness();
                this->readinessBatchCapacity = outputBatchSize;
            }
            const auto period = [](const double fps) {
                return std::chrono::duration_cast<Clock::duration>(
                    std::chrono::duration<double>(1.0 / fps));
            };
            const auto refreshPeriod = period(refreshFps);
            const auto interval = period(std::min(outputFps, refreshFps));
            const auto batchDuration = interval * static_cast<int64_t>(outputBatchSize);
            // Apply the retained work estimate when generated work resumes.
            // Native history/relief can last longer than the sample window;
            // it must neither consume this allowance nor inherit extra lead.
            if (this->primeRecovery && outputBatchSize > 1 && generationEnabled) {
                this->readiness[0] = std::max(
                    this->recoveryReadiness.value_or(Clock::duration::zero()),
                    std::min((this->recoveryReadiness ? 2 : 4) * refreshPeriod,
                        Clock::duration(maximumReadiness)));
                this->readinessCount = 1;
                this->readinessIndex = 1;
                this->primeRecovery = false;
                this->recoveryReadiness.reset();
            }
            // Four refreshes prime unknown asynchronous work. Observed ready
            // batches can release that allowance; CPU pacing cannot enlarge it.
            const auto measuredReadiness = this->readinessCount
                ? *std::max_element(this->readiness.begin(),
                    this->readiness.begin() + this->readinessCount)
                : std::min(4 * refreshPeriod, Clock::duration(maximumReadiness));
            // A threaded presentation waiter releases source credit while
            // another batch is pending. Its deadlines already reserve those
            // slots; a second refresh of lead consumes the next frame's work
            // budget. Keep one refresh of dispatch room for shallow queues,
            // measured readiness when larger, and three for deeper queues.
            const auto reserve = (this->queuedOutputs <= outputBatchSize ? 1 : 3)
                * refreshPeriod;
            const auto bridgeReadiness = std::max(measuredReadiness,
                std::min(reserve, Clock::duration(maximumReadiness)));
            const auto lead = generationEnabled
                ? (this->lastBatchSerial ? bridgeReadiness :
                    std::max(2 * refreshPeriod, batchDuration))
                : Clock::duration::zero();
            const auto next = this->lastPresentAt
                ? *this->lastPresentAt + interval : now;
            auto presentAt = std::max(now + lead, next);
            // Completion-paced clients can return just after the previous
            // deadline. Reapplying a whole refresh of dispatch reserve then
            // adds that return delay on every batch. Keep the existing slot
            // when learned work fits and at most one batch is pending. Cold
            // start, recovery allowance, deeper queues and genuinely late
            // work retain their full lead and rebase instead of catching up.
            if (generationEnabled && this->lastBatchSerial &&
                    this->readinessCount && this->lastPresentAt &&
                    this->queuedOutputs <= outputBatchSize &&
                    next > now && next >= now + measuredReadiness)
                presentAt = next;
            this->lastPresentAt = presentAt;
            // Readiness feedback must use the allowance actually granted;
            // otherwise a retained slot would relearn its saved reserve as
            // additional GPU work and undo the phase correction.
            this->scheduledLead = std::min(lead, presentAt - now);
            this->scheduledRefreshPeriod = refreshPeriod;
            this->scheduledInterval = interval;
            if (!generationEnabled && this->generationEnabled) {
                this->resetReadiness();
                this->lastBatchAt.reset();
            }
            this->generationEnabled = generationEnabled;
            // A capped producer has already reserved its return deadline.
            // Stage this bounded batch by then so submission backpressure
            // does not consume the next source interval. Display targets and
            // readiness lead remain unchanged; late work never submits early.
            const auto submitAt = presentAt - lead - refreshPeriod;
            return Slot{
                .submitAt = std::max(now, sourceDeadline
                    ? std::min(submitAt, *sourceDeadline) : submitAt),
                .presentAt = presentAt,
            };
        }

    private:
        void resetReadiness() {
            this->clearPending();
            this->readinessCount = 0;
            this->readinessIndex = 0;
            this->readinessBatchCapacity = 0;
            this->primeRecovery = false;
            this->recoveryReadiness.reset();
        }

        void clearPending() {
            this->pending = {};
            this->submittedOutputs = 0;
            this->completedOutputs = 0;
            this->queuedOutputs = 0;
        }

        static constexpr auto maximumReadiness = std::chrono::milliseconds(100);
        struct PendingBatch {
            uint64_t firstId{};
            uint64_t firstSubmission{};
            size_t count{};
            std::array<TimePoint, GeneratedFramePlan::capacity + 1> desired{};
            std::array<TimePoint, GeneratedFramePlan::capacity + 1> outputSubmittedAt{};
            std::array<bool, GeneratedFramePlan::capacity + 1> received{};
            size_t acknowledged{};
            bool staged{};
            TimePoint submittedAt{};
            Clock::duration lead{};
            Clock::duration refreshPeriod{};
            Clock::duration queuedDuration{};
            bool observed{};
        };
        std::optional<TimePoint> lastPresentAt;
        std::optional<uint64_t> lastBatchSerial;
        std::optional<TimePoint> lastBatchAt;
        std::array<PendingBatch, 16> pending{};
        size_t batchIndex{};
        std::array<Clock::duration, 4> readiness{};
        size_t readinessIndex{};
        size_t readinessCount{};
        size_t readinessBatchCapacity{};
        Clock::duration scheduledLead{};
        Clock::duration scheduledRefreshPeriod{};
        Clock::duration scheduledInterval{};
        uint64_t submittedOutputs{};
        uint64_t completedOutputs{};
        uint64_t queuedOutputs{};
        bool generationEnabled{};
        bool primeRecovery{};
        std::optional<Clock::duration> recoveryReadiness;
    };
}

/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "swapchain/ordered_present_timeline.hpp"

#include <algorithm>
#include <array>
#include <chrono>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <optional>
#include <utility>

namespace fgvk::layer {
    /// Limits application presents before frame-generation policy observes
    /// them. Deadlines stay on an absolute cadence while the application is
    /// early, but any late frame rebases immediately so a loading stall cannot
    /// create a burst of catch-up presents.
    class RealFramePacer {
    public:
        using Clock = std::chrono::steady_clock;
        using TimePoint = Clock::time_point;

        struct OutputBatch {
            TimePoint first;
            Clock::duration interval;
            size_t count;

            [[nodiscard]] TimePoint at(const size_t index) const {
                return first + interval * static_cast<int64_t>(index);
            }
        };

        /// Observe the application boundary, not generated submissions. Learn
        /// with eight unpaced samples; once pacing is active, exclude our own
        /// measured waits when detecting sustained slower application work.
        /// This prevents a relative game limiter from feeding our waits back
        /// into an ever-increasing output interval.
        void observeSource(const TimePoint now, const bool directFixed, const size_t outputCount = 2,
                const bool releasedSource = false) {
            if (!directFixed) {
                if (this->readyOutputCount) this->resetOutputs();
                this->resetSource();
                return;
            }
            if (this->sourceReleased != releasedSource) {
                this->resetSource();
                this->sourceReleased = releasedSource;
            }
            const auto previous = this->sourceAt;
            this->sourceAt = now;
            const auto wait = std::exchange(this->sourceOutputWait, Clock::duration{});
            const auto acquireWait = std::exchange(this->sourceAcquireWait, Clock::duration{});
            // A separate wait thread can gate the producer through its frame
            // latency event. A completed real-ID wait with no overlapping
            // acquire makes that source interval completion-paced, even
            // though the output itself was delivered by our worker.
            const bool completionPaced = std::exchange(this->sourceCompletionPaced, false);
            const bool detachedOutput = this->sourceDetachedOutput && !completionPaced;
            this->sourceCapBatchRun = std::exchange(this->sourceCapBatchUsed, false)
                ? std::min(this->sourceCapBatchRun + 1, this->sourceSamples.size()) : 0;
            this->sourceInterrupted = false;
            if (!previous)
                return;
            const auto elapsed = now - *previous;
            const auto work = std::max(Clock::duration{}, elapsed - wait);
            if (elapsed <= Clock::duration::zero() || elapsed > std::chrono::milliseconds{250}) {
                this->sourceInterrupted = true;
                this->sourcePacedPeriod = this->sourceWorkPeriod = Clock::duration{};
                this->sourceCapBatchRun = 0;
                this->sourceSampleCount = this->slowerSourceSamples = this->fasterSourceSamples = 0;
                this->sourceDetachedSamples = 0;
                if (releasedSource) {
                    this->sourcePeriod = {};
                    this->previousSlowerMean = {};
                    this->sourceHasQualifiedCadence = false;
                }
                return;
            }
            if (releasedSource) {
                // A queued producer can submit several sources together, then
                // pause for their GPU work. Individual arrivals and their block
                // mean measure that burst, not throughput. Keep the entire window.
                this->sourceSamples[this->sourceSampleCount++] = elapsed;
                if (this->sourceSampleCount == this->sourceSamples.size()) {
                    Clock::duration total{};
                    for (const auto sample : this->sourceSamples) total += sample;
                    const auto mean = total / static_cast<int64_t>(this->sourceSamples.size());
                    // One slower block can be a transient. A slower period is
                    // adopted only when the previous block was also slower, at
                    // the smaller of the two means. Every slower block is kept
                    // as the reference for the next block's check.
                    const bool slowerBlock = this->sourceHasQualifiedCadence &&
                        this->sourcePeriod > Clock::duration::zero() &&
                        mean > this->sourcePeriod + this->sourcePeriod / 16;
                    if (!slowerBlock) {
                        this->sourcePeriod = mean;
                        this->previousSlowerMean = Clock::duration::zero();
                    } else {
                        if (this->previousSlowerMean > Clock::duration::zero())
                            this->sourcePeriod = std::min(mean, this->previousSlowerMean);
                        this->previousSlowerMean = mean;
                    }
                    this->sourceHasQualifiedCadence = true;
                    this->sourceSampleCount = 0;
                }
                return;
            }
            if (this->sourcePeriod > Clock::duration::zero()) {
                this->sourceInterrupted = elapsed > 2 * this->sourcePeriod;
                if (this->sourceInterrupted) {
                    this->sourceSampleCount = 0;
                    this->sourceDetachedSamples = 0;
                    this->sourcePacedPeriod = this->sourceWorkPeriod = Clock::duration{};
                    this->sourceCapBatchRun = 0;
                    this->fasterSourceSamples = 0;
                    // One hitch skips pacing without losing the estimate.
                    // Sustained >2-period arrivals are a changed workload,
                    // not eight independent hitches that can never qualify.
                    if (++this->slowerSourceSamples >= this->sourceSamples.size()) {
                        this->sourcePeriod = Clock::duration{};
                        this->sourceCapOwnsOutputs = false;
                        this->slowerSourceSamples = this->fasterSourceSamples = 0;
                    }
                    return;
                }
                // A higher game cap can be hidden by our old output sleep.
                // Two arrivals at least an eighth output slot faster release that sleep and
                // qualify the new source directly, without pacing each step
                // of an artificial ramp. Ordinary alternating jitter cannot
                // accumulate evidence across slower frames.
                // Scale the margin with the batch: at 5x our own waits can
                // occupy four fifths of the old period even after work recovers.
                const auto fasterMargin = this->sourcePeriod / static_cast<int64_t>(
                    8 * std::clamp(outputCount, size_t{2}, GeneratedFramePlan::capacity + 1));
                // A first-output phase hold can move into the next acquire.
                // Unlike readiness trading with an absolute game limiter,
                // this is measured blocking on our own retained outputs.
                // Release only the phase when faster wait-excluded work is
                // hidden by that join; keep the qualified batch interval.
                const bool phaseBlockedRecovery = this->readyOutputCount &&
                    this->readyOutputHold > fasterMargin && acquireWait > fasterMargin &&
                    this->sourceWorkPeriod > fasterMargin &&
                    elapsed <= this->sourcePacedPeriod + fasterMargin &&
                    work <= this->sourceWorkPeriod - fasterMargin;
                // A relative game limiter can hide even a modest speedup
                // behind our output span. Compare wait-excluded work only
                // with a complete previously paced window, never with the
                // initial unpaced period or the full application interval.
                // Detached delivery still has bounded joins when WSI has no
                // spare image. Preserve the acceleration test for these waits;
                // a quarter-period threshold can hide real recovery behind
                // readiness and acquisition. Detached acceleration retunes
                // the interval in place: longer jitter runs can pass any
                // consecutive-sample threshold, and must not discard eight
                // paced batches. Keep the complete source window so its
                // slower samples can correct an early-arrival estimate.
                if (elapsed <= this->sourcePeriod - fasterMargin ||
                        (wait > Clock::duration{} && this->sourceWorkPeriod > fasterMargin &&
                            elapsed <= this->sourcePacedPeriod - fasterMargin &&
                            work <= this->sourceWorkPeriod - fasterMargin) || phaseBlockedRecovery) {
                    const size_t requiredFasterSamples = !phaseBlockedRecovery && detachedOutput &&
                        elapsed > this->sourcePeriod - this->sourcePeriod / 4 ? 4 : 2;
                    if (++this->fasterSourceSamples >= requiredFasterSamples) {
                        if (detachedOutput) {
                            if (phaseBlockedRecovery)
                                this->readyOutputRequalification = 2 * this->sourceSamples.size();
                            this->sourcePeriod = std::min(this->sourcePeriod, elapsed);
                            this->fasterSourceSamples = 0;
                        } else {
                            this->sourcePeriod = Clock::duration::zero();
                            this->sourcePacedPeriod = this->sourceWorkPeriod = Clock::duration{};
                            this->sourceSampleCount = this->slowerSourceSamples = this->fasterSourceSamples = 0;
                            this->sourceDetachedSamples = 0;
                            return;
                        }
                    }
                } else {
                    this->fasterSourceSamples = 0;
                }
                // A learned game period may already be slower than a
                // nonbinding configured cap. Compare against that cap when
                // releasing its ownership, rather than the slower estimate.
                const auto slowerReference = this->sourceCapOwnsOutputs && this->activeFramesPerSecond > 0
                    ? std::min(this->sourcePeriod, std::chrono::duration_cast<Clock::duration>(
                        std::chrono::duration<double>(1.0 / this->activeFramesPerSecond)))
                    : this->sourcePeriod;
                if (detachedOutput && this->sourceCapOwnsOutputs && this->sourceCapBatchRun == 0 &&
                        elapsed > slowerReference + fasterMargin) {
                    // Detached cap delivery observes the game's full cadence.
                    // A slower game limiter must be able to replace the cap
                    // owner even though no synchronous output wait grew.
                    if (++this->slowerSourceSamples == this->sourceSamples.size()) {
                        this->sourceCapOwnsOutputs = false;
                        this->slowerSourceSamples = 0;
                    }
                } else if (!detachedOutput && (work > slowerReference ||
                        (wait > Clock::duration{} && this->sourceWorkPeriod > Clock::duration{} &&
                            elapsed >= this->sourcePacedPeriod + fasterMargin &&
                            work >= this->sourceWorkPeriod + fasterMargin))) {
                    if (++this->slowerSourceSamples == this->sourceSamples.size()) {
                        this->sourcePeriod = Clock::duration::zero();
                        this->sourcePacedPeriod = this->sourceWorkPeriod = Clock::duration{};
                        this->sourceCapOwnsOutputs = false;
                        this->sourceSampleCount = this->slowerSourceSamples = this->fasterSourceSamples = 0;
                        this->sourceDetachedSamples = 0;
                        return;
                    }
                } else {
                    this->slowerSourceSamples = 0;
                }
            }
            this->sourceWorkSamples[this->sourceSampleCount] = wait > Clock::duration{}
                ? work : Clock::duration{};
            this->sourceSamples[this->sourceSampleCount++] = elapsed;
            this->sourceDetachedSamples += detachedOutput;
            if (this->sourceSampleCount == this->sourceSamples.size()) {
                auto sorted = this->sourceSamples;
                std::sort(sorted.begin(), sorted.end());
                const auto measuredPeriod = sorted[sorted.size() / 2 - 1] +
                    (sorted[sorted.size() / 2] - sorted[sorted.size() / 2 - 1]) / 2;
                // Sample complete windows, including their slower arrivals.
                // Synchronous windows retain their existing one-way bound.
                // Complete detached-output windows retain pacing while their
                // full-source median moves in either direction. A brief host
                // acquisition wait must not switch back to one-way sampling
                // or create an eight-frame hole for ordinary timing jitter.
                this->sourcePeriod = this->sourceDetachedSamples == this->sourceSamples.size()
                    ? measuredPeriod : this->sourcePeriod > Clock::duration::zero()
                    ? std::min(this->sourcePeriod, measuredPeriod) : measuredPeriod;
                this->sourceHasQualifiedCadence = true;
                auto sortedWork = this->sourceWorkSamples;
                std::sort(sortedWork.begin(), sortedWork.end());
                if (this->fasterSourceSamples == 0 && this->slowerSourceSamples == 0) {
                    this->sourceWorkPeriod = sortedWork.front() > Clock::duration{}
                        ? sortedWork[sortedWork.size() / 2 - 1] +
                            (sortedWork[sortedWork.size() / 2] - sortedWork[sortedWork.size() / 2 - 1]) / 2
                        : Clock::duration{};
                    // Readiness can trade time with an absolute game limiter.
                    // Require the full interval to change in the same direction
                    // before treating a wait-excluded change as a new cadence.
                    this->sourcePacedPeriod = this->sourceWorkPeriod > Clock::duration{}
                        ? measuredPeriod : Clock::duration{};
                }
                this->sourceSampleCount = 0;
                this->sourceDetachedSamples = 0;
            }
        }

        void recordOutputWait(const Clock::duration wait, const bool detachedOutput = false,
                const bool pacedOutput = true) {
            this->sourceOutputWait = wait;
            if (this->readyOutputCount && (!detachedOutput || !pacedOutput))
                this->resetOutputs();
            // A readiness miss delivers no paced batch. It must not erase
            // the cadence's actual detached-delivery history: a shortened
            // estimate can cause that miss, and the following slower samples
            // must still be able to correct it. A synchronous paced batch or
            // an ordinary policy reset ends the detached episode.
            if (pacedOutput)
                this->sourceDetachedOutput = detachedOutput;
        }
        void recordAcquireWait(const Clock::duration wait) {
            // Keep evidence of how the output was submitted. A host join is
            // real wait cost, but it does not turn a detached slot into the
            // synchronous delivery path used by other transports.
            this->sourceOutputWait += wait;
            this->sourceAcquireWait += wait;
        }

        void recordCompletionPacingWait(const Clock::duration wait) {
            this->sourceOutputWait += wait;
            this->sourceCompletionPaced = wait > Clock::duration::zero();
        }
        /// Learned source period, zero until qualified. Read-only: the log-only completion
        /// spiral check (completion_spiral.hpp) reads it and changes no pacing.
        [[nodiscard]] Clock::duration learnedSourcePeriod() const { return this->sourcePeriod; }

        /// No fallback delay on a missed source interval or when preparation
        /// has already consumed a whole interval. GPU readiness shares this
        /// same bound and never starts an independent unbounded wait.
        [[nodiscard]] Clock::duration sourceReadinessBudget(const TimePoint now, const size_t count = 1,
                const bool allowDetachedOutput = false) const {
            // Once the configured cap has spaced a complete batch, a brief
            // miss must not replace that owner with readiness + output waits.
            // Those waits can consume the next cap interval and perpetuate
            // the miss. Sustained slower work requalifies in observeSource;
            // a game-owned limiter with no proven cap keeps its fallback.
            if (!this->sourceAt || this->sourceInterrupted ||
                    (this->sourceCapOwnsOutputs && !(allowDetachedOutput && this->sourceDetachedOutput)) ||
                    this->sourcePeriod <= Clock::duration::zero() || now < *this->sourceAt ||
                    count == 0 || count > GeneratedFramePlan::capacity + 1)
                return {};
            // A bounded detached batch consumes no synchronous output span.
            // Its first output follows readiness on the retained phase; the
            // worker never retains a second source batch.
            const auto span = allowDetachedOutput ? Clock::duration{} :
                (this->sourcePeriod / static_cast<int64_t>(count)) * static_cast<int64_t>(count - 1);
            return std::max(Clock::duration::zero(), std::min(
                this->sourcePeriod - span - (now - *this->sourceAt),
                std::chrono::duration_cast<Clock::duration>(std::chrono::milliseconds{50})));
        }

        /// Game-owned caps have no reserved framegen-vulkan cap slack. Detached batches
        /// share one output phase, including the gap after the prior real.
        /// Bound first-output holds to one slot. On exhaustion, observe a
        /// complete source window without those holds so faster work cannot
        /// remain hidden behind the old phase. Within-batch spacing stays on.
        ///
        /// justInTime (BH3, detachedReadyBatchJustInTime): the worker starts the
        /// batch at its own readiness, so its nominal first output is `now` and
        /// it takes no chained phase hold (see chainDetachedOutputs). A
        /// synchronous batch ignores it.
        [[nodiscard]] std::optional<OutputBatch> scheduleReadyOutputs(
                const TimePoint now, const size_t count, const bool allowDetachedOutput = false,
                const bool justInTime = false) {
            if (count < 2 || count > GeneratedFramePlan::capacity + 1 ||
                    this->sourceReadinessBudget(now, count, allowDetachedOutput) <= Clock::duration::zero()) {
                this->resetOutputs();
                return std::nullopt;
            }
            const auto interval = this->sourcePeriod / static_cast<int64_t>(count);
            if (!OrderedPresentTimeline::validRate(1.0 / std::chrono::duration<double>(interval).count())) {
                this->resetOutputs();
                return std::nullopt;
            }
            if (!allowDetachedOutput) {
                this->resetOutputs();
                return OutputBatch{now, interval, count};
            }
            return this->chainDetachedOutputs(now, interval, count, justInTime);
        }

        /// A source-cap deadline owned by the application's release wait
        /// (see swapchain/release_gate.hpp) no longer holds the present call,
        /// so there is no return deadline to plan against. Space the batch
        /// from GPU readiness, as the worker does for an uncapped source; the
        /// release wait enforces the cap itself. The cap interval is the
        /// shortest batch period. A GPU-bound source slower than a non-binding
        /// cap is spaced on its measured period at any slower length (the block
        /// mean observeSource learns; a slower period needs two consecutive
        /// slower blocks), so each generated frame sits midway between reals
        /// instead of on the cap's half slot. A source gap over 250 ms clears
        /// a released cadence, so the cap interval holds until it qualifies
        /// again. The validRate check on the resulting interval still applies.
        ///
        /// Without a cap (sourceInterval <= 0) no interval bounds the batch.
        /// Space it only on a qualified, uninterrupted measured period. Until
        /// that cadence is proven, return nullopt so the caller's ready-output
        /// path carries the warm-up.
        ///
        /// justInTime (low_latency or batch_hold): the batch's nominal first
        /// output is `now`, and the worker starts it at the batch's own readiness
        /// instead of after the previous batch's planned output phase.
        [[nodiscard]] std::optional<OutputBatch> scheduleReleasedOutputs(
                const TimePoint now, const Clock::duration sourceInterval, const size_t count,
                const bool justInTime = false) {
            if (count < 2 || count > GeneratedFramePlan::capacity + 1) {
                this->resetOutputs();
                return std::nullopt;
            }
            auto batchPeriod = sourceInterval;
            if (sourceInterval <= Clock::duration::zero()) {
                if (!this->sourceHasQualifiedCadence || this->sourceInterrupted ||
                        this->sourcePeriod <= Clock::duration::zero()) {
                    this->resetOutputs();
                    return std::nullopt;
                }
                batchPeriod = this->sourcePeriod;
            } else if (this->sourceHasQualifiedCadence && !this->sourceInterrupted &&
                    this->sourcePeriod > sourceInterval)
                batchPeriod = this->sourcePeriod;
            const auto interval = batchPeriod / static_cast<int64_t>(count);
            if (!OrderedPresentTimeline::validRate(1.0 / std::chrono::duration<double>(interval).count())) {
                this->resetOutputs();
                return std::nullopt;
            }
            return this->chainDetachedOutputs(now, interval, count, justInTime);
        }

        /// Rephase a substantially late retained tail. Normal sleep overshoot
        /// stays on its absolute clock instead of extending every period and
        /// teaching the source estimator an ever-slower cadence.
        void completeOutputBatch(const TimePoint lastOutput,
                const Clock::duration readinessShift = {}) {
            if (this->lastOutputAt)
                *this->lastOutputAt += readinessShift;
            if (this->readyOutputCount && this->lastOutputAt &&
                    lastOutput > *this->lastOutputAt +
                        this->sourcePeriod / static_cast<int64_t>(2 * this->readyOutputCount))
                this->lastOutputAt = lastOutput;
        }

        /// Admission/acquisition fallback can finish a ready batch on the
        /// caller. Read the clock only for that active output episode.
        void synchronousOutput() {
            if (this->readyOutputCount && this->lastOutputAt)
                this->completeOutputBatch(Clock::now());
        }

        /// Plan against the existing source-cap interval. Keep a target-output
        /// clock across changing batch counts: spacing each batch separately
        /// would produce 12.5/25 ms gaps for a 40 -> 60 FPS source/target pair.
        /// Detached Fixed delivery may extend the final slot past the source
        /// deadline; the caller retains that application-return deadline.
        [[nodiscard]] std::optional<OutputBatch> scheduleOutputs(
                const TimePoint readyAt, const TimePoint realFrameAt, const double outputFps,
                const size_t count, const bool targetClockActive,
                const bool rephaseLateFixed = false) {
            if (this->readyOutputCount) this->resetOutputs();
            if (!OrderedPresentTimeline::validRate(outputFps) ||
                    this->activeFramesPerSecond <= 0.0 || count == 0 ||
                    count > GeneratedFramePlan::capacity + 1 ||
                    (count == 1 && !targetClockActive)) {
                // A zero-generation turn belongs on the output clock only
                // when it is part of a running Fractional ledger. Startup,
                // native preference and native probes keep the source cap.
                this->resetOutputs();
                return std::nullopt;
            }
            const auto period = [](const double fps) {
                return std::chrono::duration_cast<Clock::duration>(
                    std::chrono::duration<double>(1.0 / fps));
            };
            const auto interval = period(outputFps);
            const auto sourceInterval = period(this->activeFramesPerSecond);
            const auto span = interval * static_cast<int64_t>(count - 1);
            if (span >= sourceInterval) {
                this->resetOutputs();
                return std::nullopt;
            }
            const auto latestFirst = realFrameAt - span;
            auto first = latestFirst;
            if (this->outputFramesPerSecond == outputFps && this->lastOutputAt) {
                const auto next = *this->lastOutputAt + interval;
                if (next > realFrameAt - sourceInterval)
                    first = rephaseLateFixed && !targetClockActive
                        ? std::max(next, latestFirst) : std::min(next, latestFirst);
            }
            // A GPU-ready native Fixed batch with detached final delivery may
            // miss its first slot. Retain the complete interval and the prior
            // output's phase while the source cap keeps its original clock.
            // Never retain a whole missed source interval of output debt.
            if (rephaseLateFixed && !targetClockActive && count > 1) {
                first = std::max(first, readyAt);
                // Readiness can shift the preceding batch just across the
                // source-return boundary. Keep that phase within one output
                // slot of the boundary rather than dropping the next pair.
                // Only one source batch is retained, so this cannot queue a
                // second source interval of output debt.
                if (first >= realFrameAt + interval) {
                    this->resetOutputs();
                    return std::nullopt;
                }
            }
            // Never compress an overdue output batch into catch-up presents.
            if (first < readyAt || (this->lastOutputAt && first <= *this->lastOutputAt)) {
                this->resetOutputs();
                return std::nullopt;
            }
            this->outputFramesPerSecond = outputFps;
            this->lastOutputAt = first + span;
            if (this->sourceAt && !targetClockActive) {
                this->sourceCapBatchUsed = true;
                // Cold cap startup keeps its immediate owner. Once a game
                // cadence is learned, one burst or partial-batch return must
                // not permanently suppress its ready-output fallback.
                if (!this->sourceHasQualifiedCadence || this->sourceCapOwnsOutputs ||
                        this->sourceCapBatchRun + 1 >= this->sourceSamples.size())
                    this->sourceCapOwnsOutputs = true;
            }
            return OutputBatch{first, interval, count};
        }

        /// Continue the previous detached batch's output phase. The worker
        /// retains one source batch, so its final output must leave before
        /// the next source normally arrives: otherwise that present, or the
        /// acquire before it, joins the worker on the application's producing
        /// thread. VKD3D-Proton runs both on its D3D12 queue-submission
        /// thread, where any join stalls later game submissions. Bound the
        /// phase hold to three quarters of a slot and shorten only that gap.
        ///
        /// justInTime batches (released or detached ready batches with low_latency
        /// or batch_hold, BH3) take no such hold and count no requalification: their nominal first output is `now`, and the
        /// worker moves it to readiness. lastOutputAt, readyOutputCount and
        /// readyOutputHold are still written, so a later batch that is not
        /// just-in-time chains from the same bookkeeping. readyOutputHold is
        /// therefore zero for a just-in-time batch, which leaves the
        /// phase-blocked recovery in observeSource with nothing to release.
        [[nodiscard]] OutputBatch chainDetachedOutputs(
                const TimePoint now, const Clock::duration interval, const size_t count,
                const bool justInTime) {
            auto first = now;
            if (this->readyOutputCount != count) {
                this->resetOutputs();
            } else if (!justInTime && this->readyOutputRequalification) {
                --this->readyOutputRequalification;
            } else if (!justInTime && this->lastOutputAt) {
                const auto next = *this->lastOutputAt + interval;
                if (next > now) {
                    if (next - now < interval)
                        first = std::min(next, now + maximumDetachedHold(interval));
                    else
                        this->readyOutputRequalification = 2 * this->sourceSamples.size();
                }
            }
            this->readyOutputCount = count;
            this->readyOutputHold = first - now;
            this->lastOutputAt = first + interval * static_cast<int64_t>(count - 1);
            return OutputBatch{first, interval, count};
        }
        [[nodiscard]] static constexpr Clock::duration maximumDetachedHold(const Clock::duration interval) {
            return interval - interval / 4;
        }

        void resetOutputs() {
            this->lastOutputAt.reset();
            this->outputFramesPerSecond = 0.0;
            this->readyOutputCount = this->readyOutputRequalification = 0;
            this->readyOutputHold = Clock::duration{};
        }

        [[nodiscard]] TimePoint schedule(
                const TimePoint now, const double framesPerSecond,
                const bool preserveRatePhase = false) {
            // Only a late call below sets the lateness; every other path reports zero.
            this->scheduledLateness = Clock::duration{};
            if (!std::isfinite(framesPerSecond) || framesPerSecond <= 0.0) {
                if (this->activeFramesPerSecond > 0.0 || this->nextFrameAt)
                    this->reset();
                else if (!this->readyOutputCount)
                    this->resetOutputs();
                return now;
            }

            if (this->activeFramesPerSecond != framesPerSecond) {
                this->sourceCapOwnsOutputs = false;
                this->sourceCapBatchRun = 0;
                this->sourceCapBatchUsed = false;
                if (preserveRatePhase && this->activeFramesPerSecond > 0.0 && this->nextFrameAt) {
                    // A governor's small rate adjustment belongs to the same
                    // pacing episode. Move its next boundary without granting
                    // a free frame or discarding the Adaptive output clock.
                    *this->nextFrameAt += std::chrono::duration_cast<Clock::duration>(
                        std::chrono::duration<double>(1.0 / framesPerSecond - 1.0 / this->activeFramesPerSecond));
                } else {
                    this->nextFrameAt.reset();
                    this->resetOutputs();
                }
                this->activeFramesPerSecond = framesPerSecond;
            }

            const auto interval = std::chrono::duration_cast<Clock::duration>(
                std::chrono::duration<double>(
                    1.0 / framesPerSecond
                )
            );
            if (!this->nextFrameAt) {
                this->nextFrameAt = now + interval;
                return now;
            }

            if (now >= *this->nextFrameAt) {
                // How far past its deadline this call arrived, before the boundary is re-based.
                this->scheduledLateness = now - *this->nextFrameAt;
                this->nextFrameAt = now + interval;
                return now;
            }

            const auto deadline = *this->nextFrameAt;
            *this->nextFrameAt += interval;
            return deadline;
        }

        // Lateness of the last schedule call: how far past its deadline it arrived (it starts at
        // once). Zero for an early, first, uncapped or rate-changed call. present.cpp subtracts it
        // from the low latency lead.
        [[nodiscard]] Clock::duration lastLateness() const { return this->scheduledLateness; }

        void reset() {
            this->nextFrameAt.reset();
            this->activeFramesPerSecond = 0.0;
            this->scheduledLateness = Clock::duration{};
            this->resetOutputs();
            this->resetSource();
        }

    private:
        void resetSource() {
            this->sourceAt.reset();
            this->sourcePeriod = this->sourceOutputWait = this->sourceAcquireWait = Clock::duration::zero();
            this->previousSlowerMean = Clock::duration::zero();
            this->sourcePacedPeriod = this->sourceWorkPeriod = Clock::duration{};
            this->sourceCapOwnsOutputs = false;
            this->sourceHasQualifiedCadence = this->sourceCapBatchUsed = false;
            this->sourceCapBatchRun = 0;
            this->sourceSampleCount = this->slowerSourceSamples = this->fasterSourceSamples = 0;
            this->sourceDetachedSamples = 0;
            this->sourceDetachedOutput = false;
            this->sourceCompletionPaced = false;
            this->sourceInterrupted = false;
            this->sourceReleased = false;
        }
        std::optional<TimePoint> sourceAt;
        std::array<Clock::duration, 8> sourceSamples{};
        std::array<Clock::duration, 8> sourceWorkSamples{};
        Clock::duration sourceWorkPeriod{}, sourcePacedPeriod{};
        Clock::duration sourcePeriod{}, sourceOutputWait{};
        // Mean of the latest slower released block; zero when none is pending.
        Clock::duration previousSlowerMean{};
        Clock::duration sourceAcquireWait{}, readyOutputHold{};
        size_t sourceSampleCount{}, slowerSourceSamples{}, fasterSourceSamples{};
        size_t sourceDetachedSamples{};
        bool sourceInterrupted{};
        bool sourceReleased{};
        bool sourceDetachedOutput{};
        bool sourceCompletionPaced{};
        bool sourceCapOwnsOutputs{};
        bool sourceHasQualifiedCadence{}, sourceCapBatchUsed{};
        size_t sourceCapBatchRun{};
        double activeFramesPerSecond{0.0};
        std::optional<TimePoint> nextFrameAt;
        Clock::duration scheduledLateness{};
        double outputFramesPerSecond{0.0};
        std::optional<TimePoint> lastOutputAt;
        size_t readyOutputCount{}, readyOutputRequalification{};
    };
}

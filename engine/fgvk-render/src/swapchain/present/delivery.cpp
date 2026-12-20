/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "fgvk-common/helpers/errors.hpp"
#include "fgvk-common/vulkan/image.hpp"
#include "fgvk-common/vulkan/semaphore.hpp"
#include "fgvk-common/vulkan/vulkan.hpp"
#include "present_diagnostics.hpp"
#include "presentation_policy.hpp"
#include "swapchain/inline_generation.hpp"
#include "swapchain/present/internal.hpp"
#include "swapchain/retirement.hpp"
#include "swapchain/swapchain.hpp"

#include <algorithm>
#include <array>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <iostream>
#include <optional>
#include <span>
#include <vulkan/vulkan_core.h>

using namespace fgvk;
using namespace fgvk::layer;

using namespace fgvk::layer::present_detail;

bool Swapchain::generationReady(const PresentInvocation& invocation, DiagnosticsClock::time_point presentNow) {
    const auto& vk = invocation.vk;
    // A compute worker without a spare graphics queue may still receive
    // a present from a different application family. Materialize the real
    // image without ever submitting to the application's other queue.
    if (this->info.deferredPresentQueue && this->info.deferredPresentQueue->computeOnly() &&
            invocation.queue != vk.queue()) {
        this->ensureHistoryWarmup();
        return false;
    }
    if (!this->applyPendingFrameGenerationResources(vk))
        return false;

    // Frame generation is live-disabled; hand the game's own image directly
    // to the driver without copies, model scheduling or generated images. A
    // scaling-engine process may still attach its preallocated WSI-retirement
    // fence so natural resolution changes remain safe.
    if (!effectiveFrameGenerationEnabled(this->profile) ||
            !this->colorPipeline.generationSupported || !this->internalPresent) {
        return false;
    }
    const auto replacementStabilization =
        this->recoveryState.replacementBackendStabilization.beforeFrame(
            presentNow
        );
    if (replacementStabilization.bypassBackend)
        return false;
    if (replacementStabilization.resumed)
        this->ensureHistoryWarmup();
    if (!this->recoverBackendIfReady(vk))
        return false;

    return true;
}

VkResult Swapchain::deliverFrame(PresentInvocation& invocation, DiagnosticsClock::time_point presentNow,
        const OutputPacing& pacing) {
    if (!this->generationReady(invocation, presentNow))
        return this->presentNativeFrame(invocation);

    const auto& vk = invocation.vk;
    bool orderedAcquireRecoveryProbe = false;
    bool boundedOrderedAcquireProbe = false;
    if (this->privateOrderedTransport) {
        const auto recovery =
            this->recoveryState.orderedAcquireRecovery.beforePresent(
                presentNow
            );
        if (recovery.bypassGeneration) {
            // No backend work or synthetic swapchain acquire is attempted
            // until the direct-failure retry deadline.
            return this->presentNativeFrame(invocation);
        }
        orderedAcquireRecoveryProbe = recovery.limitGeneratedFrames;
        boundedOrderedAcquireProbe = recovery.boundedAcquireProbe;
        if (recovery.beginHistoryWarmup) {
            this->ensureHistoryWarmup();
            this->fixedRefreshBudget.reset();
        }
    }

    const auto swapchainImage = this->applicationImageFor(invocation.imageIndex);
    // Presentation counters continue across live-off intervals, while the
    // backend's temporal history does not. Index sources by frames actually
    // submitted to the backend so native-only frames cannot invert history.
    const auto& sourceImage = this->sourceImages.at(
        this->frameState.backendFrameIndex % 2
    );
    auto plan = this->prepareFramePlan(
        invocation.cadenceStarted, orderedAcquireRecoveryProbe
    );
    plan.boundedOrderedAcquireProbe = boundedOrderedAcquireProbe;

    this->frameState.nextSourceReleaseTimelineValue = 0;
    // Resolve prior work before acquiring any generated images or reusing
    // their acquire semaphores. A fence-budget miss must leave no new image
    // held by this plan when it falls back to native presentation.
    const auto renderFenceStarted = startPhaseTimer();
    const bool renderFenceReady = this->prepareRenderFence(vk);
    plan.renderFenceWaitDuration = finishPhaseTimer(
        renderFenceStarted
    );
    if (!renderFenceReady) {
        this->handleRenderFenceBudgetMiss();
        return this->presentNativeFrame(invocation);
    }

    if (this->privateOrderedTransport) {
        plan.configuredAcquireTimeout = orderedGeneratedBatchAcquireBudget(
            this->info.requestedMinImageCount, this->info.images.size(),
            plan.requestedGeneratedFrames.size(), plan.configuredAcquireTimeout
        );
    }
    const bool headroomTightOrderedBatch =
        this->privateOrderedTransport && !orderedAcquireRecoveryProbe &&
        orderedGeneratedBatchNeedsNonblockingAdmission(
            this->info.requestedMinImageCount,
            this->info.images.size(),
            plan.requestedGeneratedFrames.size()
        );
    const bool nativeFirstOrderedBatch = headroomTightOrderedBatch;
    if (nativeFirstOrderedBatch) {
        this->preacquireGeneratedImages(
            invocation, plan, true, 0, true
        );
    }
    size_t scheduledGeneratedFrameCount = plan.generatedImagesPreacquired
        ? plan.admittedGeneratedFrameCount
        : plan.requestedGeneratedFrames.size();
    plan.scheduledGeneratedFrames = scheduleAdmittedGeneratedFrames(
        plan.requestedGeneratedFrames, scheduledGeneratedFrameCount
    );
    bool bypassGeneratedFrames = plan.historyWarmupActive ||
        plan.scheduledGeneratedFrames.empty();

    if (orderedAcquireProbeEligible(orderedAcquireRecoveryProbe,
            plan.historyWarmupActive, plan.requestedGeneratedFrames.size())) {
        // After a genuine native drain, one single-image probe uses the
        // configured acquire contract or one confirmed display period. Failure
        // is terminal for this attempt and returns to backoff instead of
        // leaving recovery permanently probe-pending.
        const uint64_t recoveryAcquireTimeout = boundedOrderedAcquireProbe
            ? orderedRecoveryAcquireTimeout(
                std::nullopt, plan.configuredAcquireTimeout
            )
            : 0;
        this->preacquireGeneratedImages(
            invocation, plan, false, recoveryAcquireTimeout
        );
        if (plan.admittedGeneratedFrameCount == 0) {
            const auto probeFinishedAt = DiagnosticsClock::now();
            const auto miss = this->recoveryState.orderedAcquireRecovery
                .reportNonblockingProbeUnavailable(probeFinishedAt);
            if (miss.quarantined)
                this->fixedRefreshBudget.reset();
            return this->presentNativeFrame(invocation);
        }
        scheduledGeneratedFrameCount = plan.admittedGeneratedFrameCount;
        plan.scheduledGeneratedFrames = scheduleAdmittedGeneratedFrames(
            plan.requestedGeneratedFrames, scheduledGeneratedFrameCount
        );
        bypassGeneratedFrames = false;
    }

    // An attached backend records on the application's queue, so its source copy is submitted first. The copy
    // consumes the application's wait semaphores; a scheduling failure after it presents through the copy's
    // post-copy semaphore and never waits on them again.
    const bool inlineAttached = this->attachedGeneration();
    const bool copyFirst = sourceCopyPrecedesSchedule(inlineAttached);
    if (copyFirst) {
        const auto sourceCopyStarted = startPhaseTimer();
        this->submitSourceCopy(invocation, swapchainImage, sourceImage);
        plan.submitSourceCopyDuration = finishPhaseTimer(
            sourceCopyStarted
        );
    }
    if (!bypassGeneratedFrames) {
        const auto scheduleStarted = startPhaseTimer();
        try {
            this->instance->scheduleFrames(
                this->ctx.get(), plan.scheduledGeneratedFrames.timestamps(), this->renderSlotIndex
            );
            // A detached copy has not advanced the timeline yet, so S is the value it
            // will signal. An attached copy has advanced it past S, so the same release
            // value is computed from the index after the copy.
            this->frameState.nextSourceReleaseTimelineValue = inlineAttached
                ? attachedSourceReleaseValue(this->frameState.backendTimelineIndex,
                      plan.scheduledGeneratedFrames.size())
                : this->frameState.backendTimelineIndex +
                    plan.scheduledGeneratedFrames.size();
        } catch (const std::exception& error) {
            std::cerr << "framegen-vulkan: temporarily bypassing frame generation after "
                         "backend scheduling failure; native presentation retained: "
                      << error.what() << '\n';
            this->recoveryState.backendPending = true;
            this->recoveryState.historyWarmupRemaining = 0;
            const bool preacquiredRetirement = preacquiredImagesRequireRetirement(
                plan.generatedImagesPreacquired,
                plan.admittedGeneratedFrameCount);
            if (inlineAttached) {
                // The copy's value is consumed without a batch; a broken context is marked and then stays native.
                this->abandonInlineSourceFrame();
                const VkSemaphore fallbackSemaphore = this->submitPostCopyFallback(
                    invocation, this->frameState.backendTimelineIndex - 1);
                if (scheduleFailureRoute(true, preacquiredRetirement) ==
                        ScheduleFailureRoute::PostCopyOriginal) {
                    const auto result = this->presentOriginalImage(
                        invocation, fallbackSemaphore, invocation.nextChain);
                    this->frameState.realFrameIndex++;
                    return result;
                }
                if (invocation.originalPresentDeadline)
                    invocation.waitForOutput(*invocation.originalPresentDeadline);
                const std::array postCopyWaits{fallbackSemaphore};
                return this->retireAcquiredImagesAndPresent(
                    vk, invocation.queue, invocation.swapchain, invocation.nextChain,
                    invocation.imageIndex, postCopyWaits,
                    std::span<const uint32_t>(
                        plan.preacquiredGeneratedImages.data(),
                        plan.admittedGeneratedFrameCount
                    ),
                    swapchainImage
                );
            }
            if (!preacquiredRetirement) {
                return this->presentNativeFrame(invocation);
            }
            if (invocation.originalPresentDeadline)
                invocation.waitForOutput(*invocation.originalPresentDeadline);
            return this->retireAcquiredImagesAndPresent(
                vk, invocation.queue, invocation.swapchain, invocation.nextChain,
                invocation.imageIndex, invocation.waitSemaphores,
                std::span<const uint32_t>(
                    plan.preacquiredGeneratedImages.data(),
                    plan.admittedGeneratedFrameCount
                ),
                swapchainImage
            );
        }
        if (this->pacingProfile) this->pacingProfile->backendScheduled(this->frameState.backendFrameIndex);
        if (inlineAttached && this->pacingProfile) this->pacingProfile->inlineAttachedActive();
        this->frameState.backendFrameIndex++;
        plan.scheduleFramesDuration = finishPhaseTimer(
            scheduleStarted
        );
    }
    if (!copyFirst) {
        const auto sourceCopyStarted = startPhaseTimer();
        this->submitSourceCopy(invocation, swapchainImage, sourceImage);
        plan.submitSourceCopyDuration = finishPhaseTimer(
            sourceCopyStarted
        );
    } else {
        // The copy has run before this point; the release value of this present's batch becomes current now.
        this->commitInlineSourceRelease();
    }

    this->paceOutputs(invocation, plan, pacing, bypassGeneratedFrames);
    if (bypassGeneratedFrames) {
        return this->presentHistoryOnly(invocation, plan);
    }
    this->bridgeOutputBatchSize = plan.scheduledGeneratedFrames.size() + 1;
    return this->presentGeneratedFrames(
        invocation, plan
    );
}

void Swapchain::paceOutputs(PresentInvocation& invocation, const PresentationFramePlan& plan,
        const OutputPacing& pacing, bool bypassGeneratedFrames) {
    const auto& vk = invocation.vk;
    const auto limiterArrival = invocation.limiterArrival;
    if (pacing.sourceDeadlinePacing && !plan.historyWarmupActive &&
            plan.scheduledGeneratedFrames.size() ==
                this->configuredFixedGeneratedFrames &&
            plan.scheduledGeneratedFrames.size() ==
                plan.requestedGeneratedFrames.size()) {
        // Prepare inside the cap interval in native FIFO too. Sleeping before
        // preparation leaves no cap slack and sends generated/real images as
        // one burst.
        invocation.pacedOutputs = this->realFramePacer.scheduleOutputs(
            DiagnosticsClock::now(), pacing.limiterDeadline,
            pacing.baseFpsCap * this->profile.multiplier,
            plan.scheduledGeneratedFrames.size() + 1,
            false,
            invocation.deferredOutputEligible);
        if (invocation.pacedOutputs) {
            invocation.capReadyOutputPacing = invocation.deferredOutputEligible;
            // The worker can overlap a full source period with next-frame
            // production. The shorter remaining return-cap slack is not its
            // readiness budget: using it discards spacing after CPU jitter.
            invocation.readinessDeadline = limiterArrival +
                std::chrono::duration_cast<DiagnosticsClock::duration>(
                    std::chrono::duration<double>(1.0 / pacing.baseFpsCap));
            invocation.originalPresentDeadline = invocation.pacedOutputs->at(
                invocation.pacedOutputs->count - 1);
        }
    } else if (!pacing.readyOutputPacing && !pacing.releaseGated) {
        this->realFramePacer.resetOutputs();
    }
    if (pacing.releaseGated && invocation.deferredOutputEligible && !invocation.pacedOutputs &&
            !bypassGeneratedFrames && !plan.historyWarmupActive &&
            plan.scheduledGeneratedFrames.size() == this->configuredFixedGeneratedFrames &&
            plan.scheduledGeneratedFrames.size() == plan.requestedGeneratedFrames.size()) {
        // The worker spaces the batch from readiness on the cap's output
        // interval, or on the measured source period when a GPU-bound source
        // is slower, while the game continues; the release wait owns the cap.
        const auto count = plan.scheduledGeneratedFrames.size() + 1;
        // A held batch (batch_hold) is just in time whether or not the cap's release asks for it.
        const bool justInTime = pacing.justInTime || this->profile.batch_hold;
        invocation.pacedOutputs = this->realFramePacer.scheduleReleasedOutputs(
            DiagnosticsClock::now(), pacing.capInterval, count, justInTime);
        if (invocation.pacedOutputs) {
            const auto batchPeriod = invocation.pacedOutputs->interval * static_cast<int64_t>(count);
            invocation.readyOutputPacing = true;
            // Allow two newer sources to overlap this batch. Bound its planned
            // slots so the next Present that has to join it has less spacing to wait through.
            invocation.readinessDeadline = limiterArrival + 3 * batchPeriod;
            invocation.releasedOverlap = true;
            // With just-in-time release or batch_hold the worker starts this batch at its own readiness (see
            // RealFramePacer::scheduleReleasedOutputs and the worker's justInTime rule).
            // Reflex does not change this.
            invocation.justInTime = justInTime;
            invocation.releasedOutputLimit = limiterArrival + 3 * batchPeriod +
                invocation.pacedOutputs->interval / 8;
            invocation.originalPresentDeadline = invocation.pacedOutputs->at(count - 1);
        }
    }
    if (pacing.readyOutputPacing && !invocation.pacedOutputs && !bypassGeneratedFrames &&
            !plan.historyWarmupActive &&
            plan.scheduledGeneratedFrames.size() == this->configuredFixedGeneratedFrames &&
            plan.scheduledGeneratedFrames.size() == plan.requestedGeneratedFrames.size()) {
        const auto waiting = DiagnosticsClock::now();
        const auto budget = this->realFramePacer.sourceReadinessBudget(
            waiting, plan.scheduledGeneratedFrames.size() + 1, invocation.deferredOutputEligible);
        if (budget > DiagnosticsClock::duration::zero()) {
            // A retained batch waits on the worker. Waiting here would add
            // GPU time after the game's limiter, then teach our estimator
            // that the combined delay was the game's new source cadence.
            const bool ready = invocation.deferredOutputEligible || this->syncSemaphore->wait(vk, this->frameState.backendTimelineIndex,
                static_cast<uint64_t>(std::chrono::duration_cast<std::chrono::nanoseconds>(budget).count()));
            const auto waited = DiagnosticsClock::now() - waiting;
            invocation.readinessWait += waited;
            invocation.outputWait += waited;
            if (ready) {
                // A detached batch is just in time with low_latency or batch_hold, as a released batch is
                // above. A synchronous batch is never just in time.
                const bool justInTime = detachedReadyBatchJustInTime(
                    invocation.deferredOutputEligible, pacing.justInTime, this->profile.batch_hold);
                invocation.pacedOutputs = this->realFramePacer.scheduleReadyOutputs(
                    DiagnosticsClock::now(), plan.scheduledGeneratedFrames.size() + 1,
                    invocation.deferredOutputEligible, justInTime);
                if (invocation.pacedOutputs) {
                    invocation.readyOutputPacing = true;
                    invocation.justInTime = justInTime;
                    invocation.readinessDeadline = waiting + budget;
                    invocation.originalPresentDeadline = invocation.pacedOutputs->at(
                        invocation.pacedOutputs->count - 1);
                }
            }
        }
    }
}

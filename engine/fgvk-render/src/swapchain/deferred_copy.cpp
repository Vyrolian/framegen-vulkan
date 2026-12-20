/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "swapchain/deferred_present.hpp"

namespace fgvk::layer {

// Callers hold queue->mutex and never sleep there. Every submit waits the
// binary staged semaphore, the acquire too when it succeeded, and the preceding
// copy of the same batch when set. A copy signals that image's present wait and
// the continuation. A skip signals only the continuation. Every submit signals
// the fence. The private queue's tail is signalled too (F9c, see submitPrivate).
// D7b: lowerIndex is the lower image of a
// copy and UINT32_MAX for a skip, which has no image. D7c: reason is the skip's SkipReason
// (0 for a copy) and source the batch ordinal; both only label the submit's history record.
VkResult DeferredPresent::submitGeneratedWork(DeferredPresentQueue& queue, const GeneratedCopy& copy,
        const bool acquired, const VkCommandBuffer command, const VkSemaphore presentWait,
        const uint32_t lowerIndex, const uint8_t reason, const uint64_t source) {
    // Waits, in order: the acquire when acquired, the preceding copy when set, then
    // staged, which is always the last wait. Signals: the optional present wait,
    // then the continuation.
    std::array<VkSemaphore, 3> waits{};
    uint32_t waitCount = 0;
    if (acquired) waits[waitCount++] = copy.acquireSemaphore;
    if (copy.preceding != VK_NULL_HANDLE) waits[waitCount++] = copy.preceding;
    waits[waitCount++] = copy.staged;
    const std::array<VkPipelineStageFlags, 3> stages{
        VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
        VK_PIPELINE_STAGE_ALL_COMMANDS_BIT};
    const std::array<VkSemaphore, 2> signals{presentWait, copy.continuation};
    const uint32_t signalCount = presentWait == VK_NULL_HANDLE ? 1u : 2u;
    const VkSubmitInfo submit{
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .pNext = nullptr,
        .waitSemaphoreCount = waitCount,
        .pWaitSemaphores = waits.data(),
        .pWaitDstStageMask = stages.data(),
        .commandBufferCount = command != VK_NULL_HANDLE ? 1u : 0u,
        .pCommandBuffers = command != VK_NULL_HANDLE ? &command : nullptr,
        .signalSemaphoreCount = signalCount,
        .pSignalSemaphores = signals.data() + (2 - signalCount),
    };
    const bool copying = command != VK_NULL_HANDLE;
    const SubmitTag tag{
        .kind = copying ? submitKindGeneratedCopy : submitKindGeneratedSkip,
        .applicationIndex = UINT32_MAX,
        .lowerIndex = copying ? lowerIndex : UINT32_MAX,
        .reason = reason,
        .source = source,
    };
    // The render slot fence and continuation still retire this copy.
    // Never advance the graphics-only tail from another queue. Empty
    // drain/skip submits remain on graphics.
    if (copying && copy.computeTransfer)
        return copy.submit(queue.realCopyQueue, 1, &submit, copy.fence);
    return submitPrivate(queue, copy.submit, submit, copy.fence, tag);
}

// F9b: one non-blocking attempt, made when the worker takes an internal real, so
// its lower acquire and copy finish before the deadline. Not-ready results leave
// the real to the at-deadline poll. A tryAcquire error abandons the application
// image once. A submit error does not abandon: submitCopyLocked already freed the
// image at the last submitted release value. Callers hold no lock and this never
// sleeps. Cost: a prepared real holds one lower image from here until its deadline,
// about one output interval. Right after a generated present the driver may often
// have no free lower image, so some reals fall back to the at-deadline poll; the
// internal_real_prepared= and internal_real_at_deadline= counters show the share.
// A real that is late because the lower present itself blocks is not helped. No
// latency is added: the present still happens at its deadline.
DeferredPresent::InternalPreparation DeferredPresent::prepareInternalReal(const Job& job, const bool profile) {
    const InternalRealCopy& copy = job.internal;
    // FI2: a call-prepared real is never acquired or submitted again (see run()).
    assert(!copy.prepared);
    void* const owner = copy.owner.get();
    InternalPreparation prep;
    const std::lock_guard queueLock(queue->mutex);
    uint32_t lowerIndex{};
    // XH2a: the preparation's poll is not counted (only presentInternalReal's polls are, see notePollLocked).
    const VkResult acquired = profiledLockCall(profile, prep.acquireNs, [&] {
        return copy.tryAcquire(owner, &lowerIndex, nullptr);
    }, &prep.copyAcquireReturned);
    if (acquired < 0) {
        prep.settled = true;
        prep.error = acquired;
        static_cast<void>(profiledLockCall(profile, prep.submitNs, [&] {
            return copy.abandon(owner, queue->queue, copy.applicationIndex, job.wait);
        }));
        return prep;
    }
    if (acquired != VK_SUCCESS) return prep;
    prep.lowerIndex = lowerIndex;
    const VkResult submitted = profiledLockCall(profile, prep.submitNs, [&] {
        return copy.submit(owner, queue->queue, copy.applicationIndex, lowerIndex,
            job.wait, &prep.presentWait);
    }, &prep.copySubmitReturned, &prep.copySubmitStarted);
    if (submitted < 0) {
        prep.settled = true;
        prep.error = submitted;
        return prep;
    }
    prep.prepared = true;
    return prep;
}

VkResult DeferredPresent::acquireGenerated(const Job& job, const bool profile, uint32_t& index,
        uint64_t& longestNs, Clock::time_point& returnedAt, AcquireBounds& bounds) {
    const auto& copy = job.copy;
    const auto fence = copy.acquireProbe ? copy.acquireProbe->prepare(copy.device) : VK_NULL_HANDLE;
    const auto result = profiledLockCall(profile, longestNs, [&] {
        return copy.acquire(copy.device, job.swapchain, 0, copy.acquireSemaphore, fence, &index);
    }, &returnedAt);
    if (fence != VK_NULL_HANDLE && (result == VK_SUCCESS || result == VK_SUBOPTIMAL_KHR)) {
        copy.acquireProbe->used = true;
        bounds.attached = true;
        copy.acquireProbe->sample(copy.device, returnedAt, bounds);
    }
    return result;
}

// S2: prepare only the current generated output. The single worker finishes its
// lower present before it takes the next job (including an internal real), so
// preparations never accumulate across outputs or batches. An acquired copy is
// presented even when stopping, exactly like an F9b prepared real.
DeferredPresent::InternalPreparation DeferredPresent::prepareGenerated(const Job& job, const Readiness& ready) {
    InternalPreparation prep;
    const std::lock_guard queueLock(queue->mutex);
    const bool noted = queue->history;
    const auto started = noted ? Clock::now() : Clock::time_point{};
    queue->beginCall(lowerOpAcquireGenerated, UINT32_MAX);
    const auto acquired = acquireGenerated(job, ready.profile, prep.lowerIndex,
        prep.acquireNs, prep.copyAcquireReturned, prep.copyAcquireBounds);
    queue->endCall();
    prep.acquired = acquired == VK_SUCCESS || acquired == VK_SUBOPTIMAL_KHR;
    if (noted && acquired != VK_NOT_READY && acquired != VK_TIMEOUT)
        queue->noteLower(lowerOpAcquireGenerated, job.swapchain,
            prep.acquired ? prep.lowerIndex : UINT32_MAX, acquired, ready.source,
            steadyNanoseconds(started), steadyNanoseconds(Clock::now()));
    if (acquired < 0 || (prep.acquired && prep.lowerIndex >= job.copy.imageCount)) {
        prep.settled = true;
        prep.error = acquired < 0 ? acquired : VK_ERROR_UNKNOWN;
        return prep;
    }
    if (!prep.acquired) return prep; // The unchanged path retries at the deadline.
    prep.presentWait = job.copy.presentWaits.at(prep.lowerIndex);
    const auto submitted = profiledLockCall(ready.profile, prep.submitNs, [&] {
        return submitGeneratedWork(*queue, job.copy, true,
            job.copy.copies.at(prep.lowerIndex), prep.presentWait, prep.lowerIndex,
            0, ready.source);
    }, &prep.copySubmitReturned, &prep.copySubmitStarted);
    if (submitted != VK_SUCCESS) {
        prep.settled = true;
        prep.error = submitted;
        return prep;
    }
    prep.prepared = true;
    return prep;
}

// A failed operation left these waits intact. Drain only known producers, with
// the fence on the same submit. No lower image is reused after this failure.
VkResult DeferredPresent::drainFailedLocked(const VkResult error, const std::span<const VkSemaphore> waits,
        const VkFence fence, const PFN_vkQueueSubmit fallback) {
    terminalError = error;
    if (failureDrain) return failureDrain(error, waits, fence);
    const auto submit = queueSubmit ? queueSubmit : fallback;
    if (!submit) return error;
    constexpr std::array<VkPipelineStageFlags, 3> stages{
        VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
        VK_PIPELINE_STAGE_ALL_COMMANDS_BIT};
    assert(waits.size() <= stages.size());
    const VkSubmitInfo drain{
        .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
        .waitSemaphoreCount = static_cast<uint32_t>(waits.size()),
        .pWaitSemaphores = waits.data(), .pWaitDstStageMask = stages.data(),
    };
    return retryAllocationFailure([&] { return submit(queue->queue, 1, &drain, fence); });
}

void DeferredPresent::drainGeneratedLocked(const GeneratedCopy& copy, bool acquired, VkSemaphore& missing,
        Completion& result) {
    std::array<VkSemaphore, 3> waits{};
    size_t count{};
    if (acquired) waits[count++] = copy.acquireSemaphore;
    if (copy.preceding && copy.preceding != missing) waits[count++] = copy.preceding;
    waits[count++] = copy.staged;
    missing = copy.continuation;
    const auto drained = drainFailedLocked(terminalError, std::span{waits}.first(count), copy.fence, copy.submit);
    if (drained != VK_SUCCESS) result.unsubmittedRenderFence = copy.fence;
}

// Allocation failure leaves the lower image acquired, its binary wait untouched
// and its fence unassociated. All other results must pass through without replay.
void DeferredPresent::submitLowerLocked(const Job& job, const Readiness& ready, const VkPresentInfoKHR& info,
        Completion& result) {
    std::optional<dma::CommitTarget> target;
    if (result.timedCommit) target.emplace(result.scheduled);
    result.result = retryAllocationFailure([&] {
        return attributedPresent(reflexMarkers, job.swapchain, job.reflexPresentId, [&] {
            return ready.observer && ready.observe
                ? ready.observe(ready.observer.get(), present, lowerQueue(),
                    info, ready.context, ready.source, job.generated, &result.feedback)
                : present(lowerQueue(), &info);
        });
    });
    if (allocationFailure(result.result)) {
        const auto fence = job.metadata.fence;
        const auto drained = drainFailedLocked(result.result, {info.pWaitSemaphores, 1}, fence, job.copy.submit);
        if (drained != VK_SUCCESS) result.unsubmittedPresentFence = fence;
        result.fenceHandled = true;
        result.skipped = true;
        result.skipReason = SkipReason::Error;
    }
}

// The present half of an internal real, shared by the prepared and the at-deadline
// paths, so the chain, observer and copy status are the same on both. Callers hold
// queue->mutex. presentWait is the signal of the copy into lowerIndex.
// onScreenId is the chain's on-screen ID node value when the gate is active (see run()), else null.
// RP1: unmoved is the real's unmoved deadline, recorded with its actual start for the lead (see noteLeadCallLocked).
void DeferredPresent::presentLower(const Job& job, const Readiness& ready, const void* chain,
        const uint32_t lowerIndex, const VkSemaphore presentWait, Completion& result,
        uint64_t* const onScreenId, const Clock::time_point unmoved) {
    const VkPresentInfoKHR info{
        .sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
        .pNext = chain,
        .waitSemaphoreCount = 1, .pWaitSemaphores = &presentWait,
        .swapchainCount = 1, .pSwapchains = &job.swapchain,
        .pImageIndices = &lowerIndex,
    };
    result.imageIndex = lowerIndex;
    result.presentWait = presentWait;
    result.started = Clock::now();
    // GP1: the lower ID is handed out here, under queue->mutex, in the order the presents are made.
    if (onScreenIds) *onScreenId = onScreenIds->allocate();
    queue->beginCall(lowerOpPresentReal, lowerIndex);
    result.presentId = present_diagnostics::lowerPresentId(chain);
    submitLowerLocked(job, ready, info, result);
    queue->endCall();
    result.finished = Clock::now();
    if (!outputQueue) queue->markPresentLocked(ready.context, ready.source, result.feedback, job.generated);
    noteLeadCallLocked(ready, job.generated, result.started, unmoved);
    observeRealLeadLocked(ready.context);
    if (onScreenIds) noteOnScreenLocked(job, ready, *onScreenId, result.result);
    // D7d: the lower present is noted with its source, only when history is set.
    if (queue->history)
        queue->noteLower(lowerOpPresentReal, job.swapchain, lowerIndex, result.result, ready.source,
            steadyNanoseconds(result.started), steadyNanoseconds(result.finished));
    // The present call alone: started and finished bracket it.
    if (ready.profile) result.lockPresentNs = nanosecondsOf(result.finished - result.started);
    if (ready.copyStatus && ready.copyFence) {
        result.copyChecked = true;
        result.copyStatus = ready.copyStatus(ready.device, ready.copyFence);
        result.copySampledAt = Clock::now();
    }
}

// The real output of an internal application image, produced by this worker
// at its deadline unless prepareInternalReal already copied it. It never gives up
// or skips: the loop ends when a lower image is copied and presented, or when the
// application image is abandoned on a lower error or while stopping. Each attempt
// holds queue->mutex for tryAcquire and the copy/present only, and sleeps outside it.
void DeferredPresent::presentInternalReal(Job& job, const Readiness& ready, const void* chain, Completion& result,
        uint64_t* const onScreenId, const Clock::time_point unmoved) {
    const InternalRealCopy& copy = job.internal;
    // FI2: a call-prepared real is presented from its preparation, never from a worker copy (see run()).
    assert(!copy.prepared);
    void* const owner = copy.owner.get();
    result.workerCopy = true;
    uint32_t lowerIndex{};
    VkSemaphore presentWait{};
    bool lockStarted{};
    // XH2a: this real's polls for a lower image, and its wait (see WorkerRealWait).
    WorkerRealWait wait;
    for (;;) {
        bool stopped{};
        {
            const std::lock_guard lock(mutex);
            stopped = stopping;
        }
        if (ready.trace && !lockStarted) result.queueLockStarted = Clock::now();
        lockStarted = true;
        VkResult error = VK_SUCCESS;
        SkipReason reason = SkipReason::Error;
        {
            const std::lock_guard queueLock(queue->mutex);
            if (ready.trace) result.queueLockAcquired = Clock::now();
            if (stopped) {
                error = VK_ERROR_UNKNOWN;
                reason = SkipReason::Stopping;
            } else {
                LowerPoll poll = LowerPoll::Error;
                const VkResult acquired = profiledLockCall(ready.profile, result.lockAcquireNs, [&] {
                    return copy.tryAcquire(owner, &lowerIndex, &poll);
                }, &result.copyAcquireReturned);
                notePollLocked(wait, acquired == VK_SUCCESS ? LowerPoll::Acquired : poll);
                if (acquired == VK_SUCCESS) {
                    finishWorkerRealWait(wait, ready);
                    const VkResult submitted = profiledLockCall(ready.profile, result.lockSubmitNs, [&] {
                        return copy.submit(owner, queue->queue, copy.applicationIndex, lowerIndex,
                            job.wait, &presentWait);
                    }, &result.copySubmitReturned, &result.copySubmitStarted);
                    if (submitted < 0) {
                        result.imageIndex = lowerIndex;
                        result.skipped = true;
                        result.skipReason = SkipReason::Error;
                        result.started = result.finished = Clock::now();
                        result.result = submitted;
                        return;
                    }
                    presentLower(job, ready, chain, lowerIndex, presentWait, result, onScreenId, unmoved);
                    return;
                }
                if (acquired < 0) {
                    error = acquired;
                }
            }
            if (error != VK_SUCCESS) {
                // The wait ends with the real: a stop, or an acquire error that abandons it.
                finishWorkerRealWait(wait, ready);
                // Frees the application image without a present. Nothing is left acquired.
                static_cast<void>(profiledLockCall(ready.profile, result.lockSubmitNs, [&] {
                    return copy.abandon(owner, queue->queue, copy.applicationIndex, job.wait);
                }));
                result.skipped = true;
                result.skipReason = reason;
                result.started = result.finished = Clock::now();
                result.result = error;
                return;
            }
        }
        std::this_thread::sleep_for(std::chrono::microseconds{250});
    }
}

}

/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "swapchain/internal_images_impl.hpp"
#include "swapchain/present_layout.hpp"
#include "pnext_chain.hpp"
namespace fgvk::layer {

    namespace {
        // A timeline counter read for the host acquire path. It never waits, and a failed
        // read reads as zero, which refuses every nonzero wait value. The caller checks that
        // GetSemaphoreCounterValueKHR is loaded.
        uint64_t timelineCounter(const vk::VulkanDeviceFuncs& funcs, const VkDevice device,
                const VkSemaphore semaphore) {
            uint64_t value = 0;
            if (funcs.GetSemaphoreCounterValueKHR(device, semaphore, &value) != VK_SUCCESS)
                return 0;
            return value;
        }
    }

    VkResult InternalSwapchainImages::Impl::releaseLocked(const VkQueue submitQueue,
            const uint32_t applicationIndex, const std::span<const VkSemaphore> waits, const VkFence fence) {
        // The signal goes on the timeline of submitQueue, and no other wait is added.
        const ReleaseSignal signal = releaseSignalOn(submitQueue);
        const uint64_t value = signal.value;
        // Worker recovery has at most acquire, preceding and staged waits. Only
        // a caller's unbounded semaphore list can need dynamic storage.
        constexpr std::array<VkPipelineStageFlags, 3> stages{
            VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
            VK_PIPELINE_STAGE_ALL_COMMANDS_BIT};
        constexpr std::array<uint64_t, 3> waitValues{};
        std::vector<VkPipelineStageFlags> extraStages;
        std::vector<uint64_t> extraValues;
        if (waits.size() > stages.size()) {
            extraStages.assign(waits.size(), VK_PIPELINE_STAGE_ALL_COMMANDS_BIT);
            extraValues.resize(waits.size());
        }
        const VkSemaphore releaseHandle = timelineHandle(signal.timeline);
        const VkTimelineSemaphoreSubmitInfo timeline{
            .sType = VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO,
            .waitSemaphoreValueCount = static_cast<uint32_t>(waits.size()),
            .pWaitSemaphoreValues = extraValues.empty() ? waitValues.data() : extraValues.data(),
            .signalSemaphoreValueCount = 1,
            .pSignalSemaphoreValues = &value,
        };
        const VkSubmitInfo submit{
            .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
            .pNext = &timeline,
            .waitSemaphoreCount = static_cast<uint32_t>(waits.size()),
            .pWaitSemaphores = waits.data(),
            .pWaitDstStageMask = extraStages.empty() ? stages.data() : extraStages.data(),
            .commandBufferCount = 0,
            .pCommandBuffers = nullptr,
            .signalSemaphoreCount = 1,
            .pSignalSemaphores = &releaseHandle,
        };
        // The private queue also signals the F9c tail.
        const auto enqueue = [&] {
            return submitQueue == queue->queue
                ? submitPrivate(*queue, funcs.QueueSubmit, submit, fence,
                    SubmitTag{.kind = submitKindRelease, .applicationIndex = applicationIndex})
                : funcs.QueueSubmit(submitQueue, 1, &submit, fence);
        };
        const VkResult result = applicationIndex == UINT32_MAX
            ? retryAllocationFailure(enqueue) : submitPresentRelease(fence, enqueue);
        if (result == VK_SUCCESS) {
            lastValueOf(signal.timeline) = value;
            if (applicationIndex == UINT32_MAX)
                lastRejectedRealReleaseValue = value;
            else
                static_cast<void>(ring.complete(applicationIndex, value, signal.timeline));
        } else {
            failSticky(result);
            if (applicationIndex != UINT32_MAX) {
                static_cast<void>(ring.complete(applicationIndex, lastValueOf(signal.timeline), signal.timeline));
            } else {
                // Even if no drain could be submitted, destruction must still cover the
                // copy that wrote the lower image, including a call-side preparation.
                lastRejectedRealReleaseValue = lastReleaseValue;
                lastRejectedComputeReleaseValue = lastComputeReleaseValue;
                // Generated copies signal the private queue tail, not the real release.
                lastRejectedTailValue = queue->tailNext;
                const std::lock_guard leafLock(leaf);
                lastRejectedCallReleaseValue = lastCallReleaseValue;
            }
        }
        return result;
    }

    std::span<const VkImage> InternalSwapchainImages::images() const noexcept {
        return impl->images;
    }

    uint32_t InternalSwapchainImages::lowerImageCount() const noexcept {
        return static_cast<uint32_t>(impl->lowerImages.size());
    }

    uint32_t InternalSwapchainImages::applicationImageCount() const noexcept {
        return static_cast<uint32_t>(impl->images.size());
    }

    bool InternalSwapchainImages::isAcquired(const uint32_t index) const {
        return impl->ring.isAcquired(index);
    }

    VkResult InternalSwapchainImages::acquireApplicationImage(const uint64_t timeout,
            const VkSemaphore semaphore, const VkFence fence,
            const bool deferredSuboptimal, uint32_t* const imageIndex) {
        if (const auto sticky = impl->sticky.load(); sticky != VK_SUCCESS)
            return sticky;
        // The split is observed only with the pacing profile. Clock reads never
        // change the waits, locks or submissions below.
        const bool measured = present_diagnostics::pacingProfileEnabled();
        const auto ringStarted = measured ? present_diagnostics::Clock::now() : present_diagnostics::Clock::time_point{};
        // Waits without any lock held when the timeout is finite or unlimited.
        // complete() wakes the wait when a presented image finishes its copy.
        const auto index = impl->ring.acquireWait(timeout);
        if (!index) {
            // An error that woke this wait is returned, not a timeout.
            if (const auto error = impl->sticky.load(); error != VK_SUCCESS)
                return error;
            return timeout == 0 ? VK_NOT_READY : VK_TIMEOUT;
        }

        // The release timeline orders the acquired image after its last copy. FI2b: the stored
        // stamp names the timeline that copy signalled (private or game queue), and the wait uses that one.
        // Safety of the wait value: an index returns to Free only through complete(),
        // which stores a value whose release-timeline signal submit already returned
        // VK_SUCCESS (submitCopyLocked and releaseLocked; after a failed submit, the last
        // value that was submitted), or through release/releaseAll, which keep the value
        // already stored. So the release signal is submitted before this acquire. The
        // index is Acquired by this call, so complete() cannot change its value between
        // the read and the signal.
        const ReleaseStamp stamp = impl->ring.releaseValueOf(*index);
        const uint64_t waitValue = stamp.value;
        const VkSemaphore waitHandle = impl->timelineHandle(stamp.timeline);

        // F10, host path. Both waited values are checked on the host, and counter reads never
        // wait. Once the release value and the tail value are reached, the GPU would pass both
        // waits at once, so the application's semaphore can be signalled on the host. The signal
        // is a temporary import of an already-signalled SYNC_FD payload (fd -1, the sync-fd rule
        // of the Vulkan specification; Mesa's WSI signals an acquire this way). The application's
        // acquire semaphore has no pending operations (VUID-vkAcquireNextImageKHR-semaphore-01286),
        // and a SYNC_FD import has copy transference, so it takes the temporary flag
        // (VUID-VkImportSemaphoreFdInfoKHR-handleType-03263).
        // Ordering: a queued submit runs its signal after every private batch submitted before it.
        // tailSubmitted is the last tail value whose submit returned VK_SUCCESS, so the tail counter
        // reaching it means every such batch has completed. A batch still inside its submit under
        // queue->mutex is not covered. The queued path waits for that lock; this path does not, the
        // same gap as F9c.
        const bool hostDisabled = impl->queue->hostAcquireDisabled.load(std::memory_order_acquire);
        const bool tailPresent = impl->queue->tail != VK_NULL_HANDLE;
        const bool functionsLoaded = impl->funcs.GetSemaphoreCounterValueKHR != nullptr &&
            impl->funcs.ImportSemaphoreFdKHR != nullptr;
        // Counters are read only when every other condition holds, and only for a nonzero value.
        const bool hostCandidate = fence == VK_NULL_HANDLE && semaphore != VK_NULL_HANDLE &&
            tailPresent && functionsLoaded && !hostDisabled;
        const uint64_t tailValue = hostCandidate
            ? impl->queue->tailSubmitted.load(std::memory_order_acquire) : 0;
        const uint64_t releaseCounter = hostCandidate && waitValue != 0
            ? timelineCounter(impl->funcs, impl->device, waitHandle) : 0;
        const uint64_t tailCounter = hostCandidate && tailValue != 0
            ? timelineCounter(impl->funcs, impl->device, impl->queue->tail) : 0;
        // When this acquire read the tail counter, for the per-acquire record. No extra read.
        const auto tailSeen = measured && tailCounter != 0
            ? present_diagnostics::Clock::now() : present_diagnostics::Clock::time_point{};
        bool signalledOnHost = false;
        if (hostAcquireEligible(fence, semaphore, hostDisabled, tailPresent, functionsLoaded,
                waitValue, releaseCounter, tailValue, tailCounter)) {
            if (measured)
                impl->noteAcquireProbe(*index, waitValue, tailValue);
            const VkImportSemaphoreFdInfoKHR importInfo{
                .sType = VK_STRUCTURE_TYPE_IMPORT_SEMAPHORE_FD_INFO_KHR,
                .semaphore = semaphore,
                .flags = VK_SEMAPHORE_IMPORT_TEMPORARY_BIT,
                .handleType = VK_EXTERNAL_SEMAPHORE_HANDLE_TYPE_SYNC_FD_BIT,
                .fd = -1,
            };
            const VkResult imported = impl->funcs.ImportSemaphoreFdKHR(impl->device, &importInfo);
            if (imported == VK_SUCCESS) {
                signalledOnHost = true;
                impl->hostAcquires.at(*index).store(semaphore, std::memory_order_relaxed);
                if (measured) {
                    present_diagnostics::recordPacingAcquire(true, ringStarted,
                        present_diagnostics::Clock::now(), {}, tailValue, tailSeen);
                }
            } else if (!impl->queue->hostAcquireDisabled.exchange(true)) {
                // A failed import is not an acquire error: this acquire takes the queued path.
                std::cerr << "framegen-vulkan: host acquire signal disabled: result="
                          << static_cast<int>(imported) << '\n';
            }
        }

        if (!signalledOnHost) {
            impl->hostAcquires.at(*index).store(VK_NULL_HANDLE, std::memory_order_relaxed);
            // F10, queued path: the acquire runs on the private queue under queue->mutex, as F8
            // ran it. It waits only the release value, on its timeline. No tail wait is needed for a
            // private value: this submit is on the queue that holds every earlier private batch, so
            // queue order runs its signal after them. The release value's signal was submitted before
            // (see above), so the wait satisfies VUID-vkQueueSubmit-pWaitSemaphores-03238.
            const auto lockRequested = measured ? present_diagnostics::Clock::now() : present_diagnostics::Clock::time_point{};
            const std::lock_guard lock(impl->queue->mutex);
            const auto lockAcquired = measured ? present_diagnostics::Clock::now() : present_diagnostics::Clock::time_point{};
            const auto lockWait = measured ? lockAcquired - lockRequested : present_diagnostics::Clock::duration{};
            VkResult submitted = VK_SUCCESS;
            const bool waitRelease = waitValue != 0;
            const bool signalSemaphore = semaphore != VK_NULL_HANDLE;
            if (waitRelease || signalSemaphore || fence != VK_NULL_HANDLE) {
                const uint32_t waitCount = waitRelease ? 1u : 0u;
                const VkPipelineStageFlags stage = VK_PIPELINE_STAGE_ALL_COMMANDS_BIT;
                const uint64_t zero = 0;
                const VkTimelineSemaphoreSubmitInfo timeline{
                    .sType = VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO,
                    .waitSemaphoreValueCount = waitCount,
                    .pWaitSemaphoreValues = &waitValue,
                    .signalSemaphoreValueCount = signalSemaphore ? 1u : 0u,
                    .pSignalSemaphoreValues = &zero,
                };
                const VkSubmitInfo submit{
                    .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
                    .pNext = &timeline,
                    .waitSemaphoreCount = waitCount,
                    .pWaitSemaphores = &waitHandle,
                    .pWaitDstStageMask = &stage,
                    .commandBufferCount = 0,
                    .pCommandBuffers = nullptr,
                    .signalSemaphoreCount = signalSemaphore ? 1u : 0u,
                    .pSignalSemaphores = &semaphore,
                };
                if (measured)
                    impl->noteAcquireProbe(*index, waitValue, 0);
                submitted = impl->funcs.QueueSubmit(impl->queue->queue, 1, &submit, fence);
                if (submitted != VK_SUCCESS) {
                    impl->failSticky(submitted);
                    static_cast<void>(impl->ring.release(*index));
                }
            }
            if (measured) {
                present_diagnostics::recordPacingAcquire(false, ringStarted,
                    present_diagnostics::Clock::now(), lockWait, 0, {});
            }
            if (submitted != VK_SUCCESS)
                return submitted;
        }

        *imageIndex = *index;
        const bool flagged = impl->lowerSuboptimal.exchange(false);
        return deferredSuboptimal || flagged ? VK_SUBOPTIMAL_KHR : VK_SUCCESS;
    }

    VkResult InternalSwapchainImages::releaseApplicationImages(
            const std::span<const uint32_t> indices) {
        return impl->ring.releaseAll(indices) ? VK_SUCCESS : VK_ERROR_VALIDATION_FAILED_EXT;
    }

    VkResult InternalSwapchainImages::waitLowerAcquireSlot(const uint64_t timeout) {
        // A zero timeout is a poll. The deferred-present owner calls it with
        // the DeferredPresentQueue mutex held, so it must never sleep there.
        const VkFence fence = impl->lowerFences.at(impl->lowerHead);
        if (timeout == 0)
            return impl->funcs.GetFenceStatus(impl->device, fence);
        return impl->funcs.WaitForFences(impl->device, 1, &fence, VK_TRUE, timeout);
    }

    VkSemaphore InternalSwapchainImages::lowerAcquireSemaphore() const {
        return impl->lowerAcquire.at(impl->lowerHead).handle();
    }

    uint32_t InternalSwapchainImages::commitLowerAcquire() {
        const uint32_t slot = impl->lowerHead;
        const VkFence fence = impl->lowerFences.at(slot);
        static_cast<void>(impl->funcs.ResetFences(impl->device, 1, &fence));
        impl->lowerHead = static_cast<uint32_t>((slot + 1) % impl->lowerFences.size());
        return slot;
    }

    void InternalSwapchainImages::markPending(const uint32_t applicationIndex) {
        static_cast<void>(impl->ring.present(applicationIndex));
    }

    VkResult InternalSwapchainImages::consumeWithoutCopy(const uint32_t applicationIndex,
            const std::span<const VkSemaphore> applicationWaits, const VkFence presentFence) {
        markPending(applicationIndex);
        const std::lock_guard lock(impl->queue->mutex);
        return impl->releaseLocked(impl->queue->queue, applicationIndex, applicationWaits, presentFence);
    }

    VkResult InternalSwapchainImages::releaseNotHandedOff(const VkQueue applicationQueue,
            const uint32_t applicationIndex, const std::span<const VkSemaphore> outstanding,
            const VkFence presentFence) {
        // The private release timeline is signalled only on the private queue. The
        // application's queue is the one this present call was made on, so the empty
        // submit here is ordered after any source copy already submitted there. It
        // signals the handoff semaphore, and the private release waits it.
        // A null applicationQueue means source copies already use the private queue.
        const VkSemaphore handoff = impl->handoff.at(applicationIndex).handle();
        const VkSubmitInfo handoffSignal{
            .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
            .signalSemaphoreCount = 1,
            .pSignalSemaphores = &handoff,
        };
        const bool needHandoff = applicationQueue != VK_NULL_HANDLE && outstanding.empty();
        const VkResult signalled = needHandoff
            ? impl->funcs.QueueSubmit(applicationQueue, 1, &handoffSignal, VK_NULL_HANDLE)
            : VK_SUCCESS;
        VkResult released;
        {
            const std::lock_guard lock(impl->queue->mutex);
            const auto waits = needHandoff && signalled == VK_SUCCESS
                ? std::span<const VkSemaphore>(&handoff, 1) : outstanding;
            released = impl->releaseLocked(impl->queue->queue, applicationIndex, waits, presentFence);
        }
        if (signalled != VK_SUCCESS)
            impl->failSticky(signalled);
        // Only a clear sticky becomes OUT_OF_DATE, so an earlier error is kept. X1: the
        // ring is woken only when this exchange stored the error.
        VkResult expected = VK_SUCCESS;
        if (impl->sticky.compare_exchange_strong(expected, VK_ERROR_OUT_OF_DATE_KHR))
            impl->ring.abort();
        return signalled != VK_SUCCESS ? signalled : released;
    }

    VkResult InternalSwapchainImages::materialize(const vk::Vulkan& vk,
            const InternalPresentImage& image, const std::span<const VkSemaphore> waits,
            uint32_t* const lowerIndex, VkSemaphore* const copied) {
        if (!image.lowerAcquire)
            return VK_ERROR_UNKNOWN;
        const VkResult recorded = ensureCopies(vk, image.applicationIndex);
        if (recorded != VK_SUCCESS)
            return recorded;

        // Synchronous paths reach here only after every older deferred batch was
        // joined, so no worker callback is using the lower-acquire slots.
        const uint32_t slot = impl->lowerHead;
        uint32_t index = 0;
        // This acquire runs without queue->mutex, so its clock reads are the only addition,
        // and only when history keeps the record.
        const bool noted = impl->queue->history;
        const int64_t acquireStartNs = noted ? steadyNanoseconds(present_diagnostics::Clock::now()) : 0;
        const VkResult acquired = image.lowerAcquire(UINT64_MAX,
            impl->lowerAcquire.at(slot).handle(), &index);
        const int64_t acquireEndNs = noted ? steadyNanoseconds(present_diagnostics::Clock::now()) : 0;
        if (acquired != VK_SUCCESS && acquired != VK_SUBOPTIMAL_KHR) {
            noteLowerError(acquired);
            if (noted) {
                const std::lock_guard lock(impl->queue->mutex);
                impl->queue->noteLower(lowerOpAcquireSync, impl->lowerSwapchain, UINT32_MAX, acquired,
                    0, acquireStartNs, acquireEndNs);
            }
            return acquired < 0 ? acquired : VK_ERROR_UNKNOWN;
        }
        if (acquired == VK_SUBOPTIMAL_KHR)
            markLowerSuboptimal();

        VkResult result = VK_SUCCESS;
        {
            const std::lock_guard lock(impl->queue->mutex);
            impl->queue->noteLower(lowerOpAcquireSync, impl->lowerSwapchain, index, acquired,
                0, acquireStartNs, acquireEndNs);
            result = submitCopyLocked(impl->queue->queue, image.applicationIndex, index, slot, waits);
        }
        if (result == VK_SUCCESS) {
            *lowerIndex = index;
            if (copied)
                *copied = impl->copied.at(index).handle();
        }
        return result;
    }

    VkResult InternalSwapchainImages::workerTryAcquire(uint32_t* const lowerIndex, LowerPoll* const poll) {
        LowerPoll reason{};
        return tryAcquireLowerLocked(lowerOpAcquireReal, lowerIndex, poll ? poll : &reason);
    }

    VkResult InternalSwapchainImages::tryAcquireLowerLocked(const uint8_t op, uint32_t* const lowerIndex,
            LowerPoll* const poll) {
        *poll = LowerPoll::Error;
        if (const auto sticky = impl->sticky.load(); sticky < 0)
            return sticky;
        // Poll only: this runs under the queue lock and must never sleep.
        const VkFence fence = impl->lowerFences.at(impl->lowerHead);
        const VkResult ready = impl->funcs.GetFenceStatus(impl->device, fence);
        if (ready != VK_SUCCESS) {
            *poll = ready < 0 ? LowerPoll::Error : LowerPoll::Fence;
            return ready < 0 ? ready : VK_NOT_READY;
        }
        uint32_t index = 0;
        // Timed and noted only with history. A poll that is not ready or timed out is not noted.
        const bool noted = impl->queue->history;
        const int64_t started = noted ? steadyNanoseconds(present_diagnostics::Clock::now()) : 0;
        impl->queue->beginCall(op, UINT32_MAX);
        const VkResult lower = impl->funcs.AcquireNextImageKHR(impl->device, impl->lowerSwapchain,
            0, impl->lowerAcquire.at(impl->lowerHead).handle(), VK_NULL_HANDLE, &index);
        impl->queue->endCall();
        if (noted && lower != VK_NOT_READY && lower != VK_TIMEOUT) {
            const bool gotImage = lower == VK_SUCCESS || lower == VK_SUBOPTIMAL_KHR;
            impl->queue->noteLower(op, impl->lowerSwapchain, gotImage ? index : UINT32_MAX,
                lower, 0, started, steadyNanoseconds(present_diagnostics::Clock::now()));
        }
        if (lower != VK_SUCCESS && lower != VK_SUBOPTIMAL_KHR) {
            noteLowerError(lower);
            *poll = lower == VK_NOT_READY || lower == VK_TIMEOUT ? LowerPoll::Acquire : LowerPoll::Error;
            return lower;
        }
        *lowerIndex = index;
        impl->workerSlot = commitLowerAcquire();
        if (lower == VK_SUBOPTIMAL_KHR)
            markLowerSuboptimal();
        *poll = LowerPoll::Acquired;
        return VK_SUCCESS;
    }

    VkResult InternalSwapchainImages::callPrepare(const VkQueue callQueue, const uint32_t callFamily,
            const uint32_t applicationIndex, const VkSemaphore continuation,
            uint32_t* const lowerIndex, VkSemaphore* const presentWait, bool* const consumed) {
        *consumed = false;
        // The copy must be recorded for the game queue's family (rule 5). The check runs before the lower
        // acquire, so a refusal takes no lower image. FP1: a refusal is an error, which counts as other, not not-ready.
        if (impl->copyFamily != callFamily)
            return VK_ERROR_FEATURE_NOT_PRESENT;
        uint32_t index = 0;
        LowerPoll poll{};
        const VkResult acquired = tryAcquireLowerLocked(lowerOpAcquireCall, &index, &poll);
        if (acquired != VK_SUCCESS)
            return acquired;
        *lowerIndex = index;
        // From here the application image is taken: submitCopyLocked frees it on success and on failure.
        *consumed = true;
        const std::array waits{continuation};
        const VkResult submitted = submitCopyLocked(callQueue, applicationIndex, index, impl->workerSlot, waits);
        if (submitted == VK_SUCCESS)
            *presentWait = impl->copied.at(index).handle();
        return submitted;
    }

    VkResult InternalSwapchainImages::waitForRejectedRealRelease(const uint64_t timeoutNs) {
        std::array<uint64_t, 4> values{};
        {
            const std::lock_guard queueLock(impl->queue->mutex);
            values = {impl->lastRejectedRealReleaseValue, impl->lastRejectedCallReleaseValue,
                impl->lastRejectedTailValue, impl->lastRejectedComputeReleaseValue};
        }
        if (!values[0] && !values[1] && !values[2] && !values[3]) return VK_SUCCESS;
        // A successful private drain also covers the call-side copy it waited on.
        // A rejected drain records the last submitted values on the two queues.
        std::array handles{impl->release->handle(), impl->callRelease->handle(), impl->queue->tail,
            impl->computeRelease ? impl->computeRelease->handle() : VK_NULL_HANDLE};
        uint32_t count{};
        for (size_t i = 0; i < values.size(); ++i) {
            if (!values[i]) continue;
            handles[count] = handles[i];
            values[count++] = values[i];
        }
        const VkSemaphoreWaitInfo waitInfo{
            .sType = VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO,
            .semaphoreCount = count,
            .pSemaphores = handles.data(),
            .pValues = values.data(),
        };
        return impl->funcs.WaitSemaphoresKHR(impl->device, &waitInfo, timeoutNs);
    }

    VkResult InternalSwapchainImages::workerSubmit(const VkQueue queue,
            const uint32_t applicationIndex, const uint32_t lowerIndex,
            const VkSemaphore continuation, VkSemaphore* const presentWait) {
        const std::array waits{continuation};
        const VkResult result = submitCopyLocked(queue, applicationIndex, lowerIndex,
            impl->workerSlot, waits);
        if (result == VK_SUCCESS && presentWait)
            *presentWait = impl->copied.at(lowerIndex).handle();
        return result;
    }

    VkResult InternalSwapchainImages::workerAbandon(const VkQueue queue,
            const uint32_t applicationIndex, const VkSemaphore continuation) {
        const std::array waits{continuation};
        return impl->releaseLocked(queue, applicationIndex, std::span{waits}.first(continuation ? 1 : 0));
    }

    VkResult InternalSwapchainImages::drainFailedOutput(const VkResult error,
            const std::span<const VkSemaphore> waits, const VkFence fence) {
        // A lower image that could not be presented stays acquired until destruction.
        // The rejected-output release signal protects the copy and the wait through retirement.
        impl->failSticky(error);
        return impl->releaseLocked(impl->queue->queue, UINT32_MAX, waits, fence);
    }

    VkResult InternalSwapchainImages::rejectPreparedReal(const VkSemaphore copied, const VkFence fence,
            bool& drained) {
        const VkResult error = stickyError();
        if (error == VK_SUCCESS) return VK_SUCCESS;
        // The copy already returned the application image to its ring. Drain its lower wait
        // before swapchain destruction and complete the application's fence on the same submit.
        const std::array waits{copied};
        const VkResult submitted = impl->releaseLocked(impl->queue->queue, UINT32_MAX, waits, fence);
        std::cerr << "framegen-vulkan: rejected prepared real on invalid swapchain: error="
                  << error << " completion_submit=" << submitted << '\n';
        drained = submitted == VK_SUCCESS;
        return drained ? error : submitted;
    }

    VkResult internalRealTryAcquire(void* const owner, uint32_t* const lowerIndex, LowerPoll* const poll) {
        return static_cast<InternalSwapchainImages*>(owner)->workerTryAcquire(lowerIndex, poll);
    }

    VkResult internalRealSubmit(void* const owner, const VkQueue queue,
            const uint32_t applicationIndex, const uint32_t lowerIndex,
            const VkSemaphore continuation, VkSemaphore* const presentWait) {
        return static_cast<InternalSwapchainImages*>(owner)->workerSubmit(
            queue, applicationIndex, lowerIndex, continuation, presentWait);
    }

    VkResult internalRealAbandon(void* const owner, const VkQueue queue,
            const uint32_t applicationIndex, const VkSemaphore continuation) {
        return static_cast<InternalSwapchainImages*>(owner)->workerAbandon(
            queue, applicationIndex, continuation);
    }

    VkResult internalRealRejectPrepared(void* const owner, const VkSemaphore copied, const VkFence fence,
            bool& drained) {
        return static_cast<InternalSwapchainImages*>(owner)->rejectPreparedReal(copied, fence, drained);
    }

    VkResult internalRealCallPrepare(void* const owner, const VkQueue callQueue, const uint32_t callFamily,
            const uint32_t applicationIndex, const VkSemaphore continuation, uint32_t* const lowerIndex,
            VkSemaphore* const presentWait, bool* const consumed) {
        return static_cast<InternalSwapchainImages*>(owner)->callPrepare(callQueue, callFamily,
            applicationIndex, continuation, lowerIndex, presentWait, consumed);
    }

    VkSemaphore InternalSwapchainImages::hostSignalledAcquire(const uint32_t applicationIndex) const noexcept {
        return applicationIndex < impl->hostAcquires.size()
            ? impl->hostAcquires[applicationIndex].load(std::memory_order_relaxed) : VK_NULL_HANDLE;
    }

    VkResult InternalSwapchainImages::stickyError() const noexcept {
        return impl->sticky.load();
    }

    void InternalSwapchainImages::noteLowerError(const VkResult error) noexcept {
        if (error == VK_ERROR_OUT_OF_DATE_KHR || error == VK_ERROR_SURFACE_LOST_KHR ||
                error == VK_ERROR_FULL_SCREEN_EXCLUSIVE_MODE_LOST_EXT) {
            impl->failSticky(error);
        }
    }

    void InternalSwapchainImages::markLowerSuboptimal() noexcept {
        impl->lowerSuboptimal.store(true);
    }
}

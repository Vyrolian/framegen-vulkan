/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "swapchain/deferred_present.hpp"

namespace fgvk::layer {

bool DeferredPresent::beginBatch(size_t limit, Readiness readiness) {
    const std::lock_guard lock(mutex);
    if (stopping || !limit || limit > capacity) return false;
    if (count == 0) {
        // The last active batch may retire after the producer polls for completions.
        // A successful completion can stay queued while the next overlap batch starts.
        if (completedQueue[0] && (!readiness.overlap || !completionRoomLocked() ||
                std::any_of(completedQueue.begin(), completedQueue.end(), [](const auto& completion) {
                    return completion && (completion->result != VK_SUCCESS || completion->readinessMiss);
                })))
            return false;
    } else if (!readiness.overlap || count == slots || !retainableLocked() || !completionRoomLocked()) {
        return false;
    }
    openSlotLocked(limit, std::move(readiness), true);
    return true;
}

void DeferredPresent::closeBatch() {
    {
        const std::lock_guard lock(mutex);
        if (count) batches[slotAt(count - 1)].open = false;
        retireFinishedHeadsLocked();
    }
    changed.notify_all();
}

bool DeferredPresent::enqueueGeneratedCopy(VkSwapchainKHR swapchain, const void* chain,
        Clock::time_point deadline, const GeneratedCopy& copy, OutputIdentity identity,
        uint64_t reflexPresentId) {
    if (copy.imageCount == 0 || copy.imageCount > maxCopyImages || !copy.acquire || !copy.submit ||
            !copy.staged || !copy.continuation)
        return false;
    const auto metadata = snapshotChain(chain);
    if (!metadata || applicationIdentified(*metadata)) return false;
    {
        const std::lock_guard lock(mutex);
        if (stopping || !newestOpenLocked()) return false;
        Batch& batch = batches[slotAt(count - 1)];
        if (batch.produced == batch.limit) return false;
        batch.jobs[batch.produced++] = {swapchain, UINT32_MAX, VK_NULL_HANDLE, *metadata, deadline, true,
            batch.readiness.trace ? Clock::now() : Clock::time_point{}, true, copy, false, {}, identity.backendFrame, identity.phase,
            false, reflexPresentId};
    }
    changed.notify_all();
    return true;
}

std::optional<DeferredPresent::Completion> DeferredPresent::finish(uint64_t timeoutNs, bool retainNewest) {
    std::unique_lock lock(mutex);
    const size_t allowed = retainNewest ? retainedBatchesLocked() : 0;
    const auto settled = [this, allowed] { return count <= allowed; };
    if (!settled()) {
        if (timeoutNs == UINT64_MAX) changed.wait(lock, settled);
        else if (timeoutNs == 0 || !changed.wait_for(lock,
                std::chrono::nanoseconds(std::min<uint64_t>(timeoutNs, INT64_MAX)),
                settled)) return std::nullopt;
    }
    if (!completedQueue[0]) return Completion{};
    Completion result = std::move(*completedQueue[0]);
    popCompletionLocked();
    return result;
}

// Shared admission for enqueue and enqueueInternalReal. The metadata snapshot,
// present-ID registration and batch rules are the same for both.
bool DeferredPresent::admit(const VkPresentInfoKHR& info, Clock::time_point deadline, bool generated,
        const InternalRealCopy* internal, OutputIdentity identity, bool directGenerated,
        uint64_t reflexPresentId, InlineCallOutcome* outcome,
        const Readiness* implicitReadiness) {
    if (outcome) *outcome = InlineCallOutcome::None;
    if (info.swapchainCount != 1 || info.waitSemaphoreCount != 1 || info.pResults ||
            !info.pSwapchains || !info.pImageIndices || !info.pWaitSemaphores)
        return false;
    const auto metadata = snapshotChain(info.pNext);
    if (!metadata) return false;
    const bool identified = applicationIdentified(*metadata);
    {
        const std::lock_guard lock(mutex);
        if (stopping) return false;
        const bool implicit = !newestOpenLocked();
        // The implicit single-image batch is sealed at creation and needs an
        // empty pipeline, as before overlap existed.
        if (implicit && (count || completedQueue[0])) return false;
        if (!implicit) {
            const Batch& open = batches[slotAt(count - 1)];
            if (open.produced == open.limit) return false;
        }
        if (implicit) openSlotLocked(1, implicitReadiness ? *implicitReadiness : Readiness{}, false);
        Batch& batch = batches[slotAt(count - 1)];
        if (identified && !registerDeliveryLocked(*metadata, info.pSwapchains[0])) {
            if (implicit) --count;
            return false;
        }
        Job job{info.pSwapchains[0], info.pImageIndices[0], info.pWaitSemaphores[0],
            *metadata, deadline, generated, batch.readiness.trace ? Clock::now() : Clock::time_point{}};
        if (internal) {
            job.internalActive = true;
            job.internal = *internal;
        }
        job.backendFrame = identity.backendFrame;
        job.phase = identity.phase;
        job.directGenerated = directGenerated;
        job.reflexPresentId = reflexPresentId;
        // A call-side copy leaves the output to the worker if the queue or lower image is unavailable.
        if (internal && internal->callPrepare && internal->callQueue && internal->owner) {
            uint32_t lowerIndex{};
            VkSemaphore presentWait{};
            bool consumed{};
            VkResult result = VK_NOT_READY;
            const bool budgetFits = inlineCallHoldFits(callHeldLocked(), internal->callBudget);
            bool lockMissed = false;
            CallCopyStatus status = CallCopyStatus::Error;
            if (budgetFits) {
                std::unique_lock queueLock(queue->mutex, std::try_to_lock);
                lockMissed = !queueLock.owns_lock();
                if (!lockMissed) {
                    result = internal->callPrepare(internal->owner.get(), internal->callQueue,
                        internal->callFamily, internal->applicationIndex, info.pWaitSemaphores[0],
                        &lowerIndex, &presentWait, &consumed);
                    if (consumed)
                        status = result == VK_SUCCESS ? CallCopyStatus::Done : CallCopyStatus::Error;
                    else
                        status = result == VK_NOT_READY ? CallCopyStatus::NotReady : CallCopyStatus::Error;
                }
            }
            if (consumed) {
                job.internal.prepared = true;
                job.internal.preparedLower = lowerIndex;
                job.internal.preparedWait = presentWait;
                job.internal.preparedError = result;
            }
            if (outcome) *outcome = classifyRealAttempt(true, budgetFits, lockMissed, status);
        }
        batch.jobs[batch.produced++] = std::move(job);
    }
    changed.notify_all();
    return true;
}

// Every pending batch must be sealed and overlappable. Batches retained this
// way are joined oldest first, keeping the newest two outputting.
bool DeferredPresent::retainableLocked() const {
    if (count == 0) return false;
    for (size_t offset = 0; offset < count; ++offset) {
        const Batch& batch = batches[slotAt(offset)];
        if (batch.open || !batch.readiness.overlap) return false;
    }
    return true;
}

// A retained join keeps the newest two sealed batches outputting. An open
// newest batch cannot be joined by its producer, so only the batches older
// than it are awaited.
size_t DeferredPresent::retainedBatchesLocked() const {
    return newestOpenLocked() ? size_t{1} : std::min(count, size_t{2});
}

// Each pending batch retires into the completion queue, and the batch being
// admitted needs one entry too. Untaken completions occupy the other entries.
bool DeferredPresent::completionRoomLocked() const {
    const auto untaken = static_cast<size_t>(std::count_if(completedQueue.begin(), completedQueue.end(),
        [](const std::optional<Completion>& entry) { return entry.has_value(); }));
    return untaken + count + 1 <= completedQueue.size();
}

void DeferredPresent::openSlotLocked(size_t limit, Readiness ready, bool open) {
    Batch& batch = batches[slotAt(count)];
    batch.produced = batch.consumed = 0;
    batch.limit = limit;
    batch.open = open;
    batch.aggregate = {};
    batch.mailboxSlot = Clock::time_point::max();
    batch.readiness = std::move(ready);
    ++count;
    updateQueuedLocked();
}

// TF3: the worker holds a whole batch while a newer true-FIFO batch is pending and the batch before the newest
// has no finished output (`consumed` counts finished outputs, and outputs present in order). With one pending
// batch the check is false. With three, a partly presented head does not hide a middle batch with no output
// presented. TF1b (lowerWaiting) keeps the flag set while a due output waits for its lower image. Called with
// mutex held after every change to count, head or consumed.
void DeferredPresent::updateQueuedLocked() {
    const bool queued = count >= 2 && batches[slotAt(count - 1)].readiness.trueFifo &&
        batches[slotAt(count - 2)].consumed == 0;
    behind->set(!stopping && (queued || lowerWaiting));
}

void DeferredPresent::popCompletionLocked() {
    for (size_t i = 0; i + 1 < completedQueue.size(); ++i)
        completedQueue[i] = std::move(completedQueue[i + 1]);
    completedQueue.back().reset();
}

// Retires only the head: completions are reported in source order.
void DeferredPresent::retireFinishedHeadsLocked() {
    while (count) {
        Batch& batch = batches[head];
        if (batch.open || batch.consumed != batch.produced) break;
        size_t free{};
        while (completedQueue.at(free)) ++free;
        completedQueue[free].emplace(std::move(batch.aggregate));
        head = (head + 1) % slots;
        --count;
    }
    updateQueuedLocked();
}

// One registry entry per live worker, shared by all of its identified batches.
// Each identified batch appends a record. A full list drops its oldest submitted
// record, and refuses the batch while every record is still unsubmitted. Waiters
// retain shared state without acquiring the Swapchain owner or the queue lock.
bool DeferredPresent::registerDeliveryLocked(const Metadata& metadata, VkSwapchainKHR swapchain) {
    if (registeredSwapchain && registeredSwapchain != swapchain) return false;
    const std::lock_guard deliveryLock(delivery->mutex);
    if (delivery->recordCount == slots) {
        const auto oldest = std::find_if(delivery->records.begin(), delivery->records.end(),
            [](const DeliveryRecord& record) { return record.submitted; });
        if (oldest == delivery->records.end()) return false;
        std::move(oldest + 1, delivery->records.end(), oldest);
        --delivery->recordCount;
    }
    try {
        const std::lock_guard registryLock(deliveriesMutex());
        deliveries().insert_or_assign({device, swapchain}, delivery);
    } catch (...) { return false; }
    registeredSwapchain = swapchain;
    delivery->records[delivery->recordCount++] = DeliveryRecord{
        .id = metadata.hasId ? metadata.id : 0,
        .id2 = metadata.hasId2 ? metadata.id2 : 0,
    };
    // The newest record starts its completion pacing from scratch.
    delivery->waitObserved = delivery->waitFinished = delivery->acquiredBeforeWait = delivery->delayTaken = false;
    delivery->completionDelay = {};
    delivery->waitFinishedAt = {};
    return true;
}

bool DeferredPresent::canReplaceReal(const Metadata& metadata) const {
#if defined(VK_EXT_present_timing)
    if (metadata.hasTiming) return false;
#endif
    if (!applicationIdentified(metadata)) return true;
    if (metadata.id && metadata.id2 && metadata.id != metadata.id2) return false;
    // Only this worker adds replaced IDs. Concurrent waits can only free space.
    const std::lock_guard lock(delivery->mutex);
    return delivery->replacedCount < delivery->replaced.size();
}

// Poll once at batch start, after its own readiness wait. Only the second pending batch
// counts, once it has an output. Copy the readiness fields under mutex, then poll Vulkan with a zero
// timeout after releasing the mutex. A batch without a readiness wait is ready. Worker thread only.
bool DeferredPresent::newerBatchReady(VkSwapchainKHR swapchain) {
    VkDevice device{};
    VkSemaphore semaphore{};
    uint64_t value{};
    PFN_vkWaitSemaphoresKHR wait{};
    {
        const std::lock_guard lock(mutex);
        if (count < 2) return false;
        const auto& next = batches[slotAt(1)];
        if (!next.produced || next.jobs[0].swapchain != swapchain) return false;
        const Readiness& newer = next.readiness;
        device = newer.device;
        semaphore = newer.semaphore;
        value = newer.value;
        wait = newer.wait;
    }
    if (!wait) return true;
    const VkSemaphoreWaitInfo waitInfo{
        .sType = VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO,
        .semaphoreCount = 1, .pSemaphores = &semaphore,
        .pValues = &value,
    };
    return wait(device, &waitInfo, 0) == VK_SUCCESS;
}

}

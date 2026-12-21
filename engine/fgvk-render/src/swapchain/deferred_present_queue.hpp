/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include "swapchain/present_marker.hpp"

#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <memory>
#include <mutex>
#include <utility>
#include <vulkan/vulkan_core.h>

namespace fgvk::layer {

// What a private submit does, kept with the submit for the stall probe. Kind 0 is the
// unknown default. An index is UINT32_MAX when the submit has none.
inline constexpr uint8_t submitKindUnknown = 0;
inline constexpr uint8_t submitKindCopy = 1;
inline constexpr uint8_t submitKindRelease = 2;
inline constexpr uint8_t submitKindGeneratedCopy = 3;
inline constexpr uint8_t submitKindGeneratedSkip = 4;
struct SubmitTag {
    uint8_t kind{submitKindUnknown};
    uint32_t applicationIndex{UINT32_MAX};
    uint32_t lowerIndex{UINT32_MAX};
    // A generated skip's SkipReason (0 = none for other kinds), and the source batch
    // ordinal the submit belongs to. Zero when unknown. Diagnostics only.
    uint8_t reason{0};
    uint64_t source{0};
};
// One private submit that returned VK_SUCCESS. A reused fence shows its newest use: the
// handle is kept as submitted, and its status is read later by the stall probe.
struct SubmitRecord {
    uint64_t tail{};
    uint8_t kind{};
    uint32_t applicationIndex{};
    uint32_t lowerIndex{};
    // Copied from the tag.
    uint8_t reason{0};
    uint64_t source{0};
    uint32_t waits{};
    VkFence fence{};
};

// The lower-image call a LowerRecord or an in-flight call describes. None (0) is no call.
// Acquires are the lower acquire of a real, of a generated output, and of a synchronous output
// (which runs without queue->mutex). Presents are the lower present of each of the three.
// An acquire of a real made at its present call on the game queue (see InternalRealCopy::callPrepare).
inline constexpr uint8_t lowerOpNone = 0;
inline constexpr uint8_t lowerOpAcquireReal = 1;
inline constexpr uint8_t lowerOpAcquireGenerated = 2;
inline constexpr uint8_t lowerOpAcquireSync = 3;
inline constexpr uint8_t lowerOpPresentReal = 4;
inline constexpr uint8_t lowerOpPresentGenerated = 5;
inline constexpr uint8_t lowerOpPresentSync = 6;
inline constexpr uint8_t lowerOpAcquireCall = 7;
// One finished lower acquire or present, with the private queue's tail value at its record.
// A zero startNs marks an entry that was never written. Times are steady-clock nanoseconds.
struct LowerRecord {
    int64_t startNs{};
    int64_t endNs{};
    uint64_t tail{};
    uint64_t swapchain{};
    uint64_t source{};
    int32_t result{};
    uint32_t lowerIndex{UINT32_MAX};
    uint8_t op{};
};
// Nanoseconds since the steady clock's epoch, the clock present_diagnostics uses.
inline int64_t steadyNanoseconds(const std::chrono::steady_clock::time_point time) {
    return std::chrono::duration_cast<std::chrono::nanoseconds>(time.time_since_epoch()).count();
}
// A handle as an integer, whether the handle type is a pointer or an integer.
template<typename Handle>
uint64_t handleBits(const Handle handle) {
    if constexpr (std::is_pointer_v<Handle>) return reinterpret_cast<uintptr_t>(handle);
    else return static_cast<uint64_t>(handle);
}

// Private worker. If graphics is full the worker can use compute alone.
// The application never receives this queue's index. Multiple surfaces
// share the lock, but never hold it while sleeping.
struct DeferredPresentQueue {
    VkQueue queue{};
    // Both private queues share the same host mutex.
    VkQueue realCopyQueue{};
    uint32_t realCopyFamily{VK_QUEUE_FAMILY_IGNORED};
    // A queue that never carries ordinary work, so a stuck frame cannot block it. Only the stall recovery submits on
    // it, under mutex. Null when the family had no room for it.
    VkQueue spare{};
    bool dmaCapable{};
    bool computeOnly() const { return queue && queue == realCopyQueue; }
    std::mutex mutex;
    // Set by the first failed host acquire signal (ImportSemaphoreFdKHR). It is never
    // cleared, so the device uses the queued acquire from then on.
    std::atomic<bool> hostAcquireDisabled{false};
    // A timeline that every tailed submit on `queue` signals with its next value (copies,
    // releases and generated work, through submitPrivate; the queued acquire is not tailed). F10: the emulated acquire reads tailSubmitted and this counter, and
    // signals on the host once both are reached. Null when the timeline could not be
    // created: then nothing is signalled or waited for it, and the host path is off.
    VkSemaphore tail{};
    // Last tail value submitted with VK_SUCCESS. Only read and written under mutex.
    uint64_t tailNext{0};
    // The same value, published after VK_SUCCESS so the acquire can wait it without mutex.
    std::atomic<uint64_t> tailSubmitted{0};
    // D7b, pacing profile only: when set, submitPrivate records each successful tailed submit
    // in recent, at recentNext % recentCount. Both are only touched under mutex. A zero tail
    // marks an entry that was never written.
    bool history{false};
    static constexpr uint32_t recentCount = 16;
    std::array<SubmitRecord, recentCount> recent{};
    uint32_t recentNext{0};
    // D7d, pacing profile only (history): the finished lower acquires and presents. Written by
    // noteLower under mutex at lowerNext % lowerCount; a zero startNs marks an entry never written.
    static constexpr uint32_t lowerCount = 24;
    std::array<LowerRecord, lowerCount> lower{};
    uint32_t lowerNext{0};
    // The lower call in flight, readable without mutex by the stall probe. callOp is
    // lowerOpNone when nothing is in flight. beginCall stores the start and the lower index before
    // the op (release), so a reader that sees the op also sees its start.
    std::atomic<uint8_t> callOp{lowerOpNone};
    std::atomic<uint32_t> callLower{UINT32_MAX};
    std::atomic<int64_t> callSinceNs{0};

    // GPU markers for the real present lead and split profiling. Submits run under mutex
    // after a lower present. The device owns the marker from setup through teardown.
    std::shared_ptr<void> marker;
    int64_t (*markAfterPresent)(void*, VkQueue, uint64_t, uint64_t, uint64_t, bool) noexcept {};
    // Set only at device creation. Resetting marker under mutex ends sampling at teardown.
    size_t (*readMarkerSamples)(void*, uint64_t*, PresentMarkerSample*, size_t) noexcept {};
    // Caller holds mutex. A present without a feedback id cannot be joined in the profile and is
    // not marked, unless the real present lead needs every present.
    int64_t markPresentLocked(const uint64_t context, const uint64_t source, const uint64_t feedback,
            const bool generated) noexcept {
        if (marker && markAfterPresent && (feedback != 0 || readMarkerSamples))
            return markAfterPresent(marker.get(), queue, context, source, feedback, generated);
        return 0;
    }
    // Caller holds mutex. Finished markers newer than *cursor.
    size_t readMarkerSamplesLocked(uint64_t* const cursor, PresentMarkerSample* const out,
            const size_t max) noexcept {
        return marker && readMarkerSamples ? readMarkerSamples(marker.get(), cursor, out, max) : 0;
    }

    // The in-flight call. Both are no-ops unless history is set.
    void beginCall(const uint8_t op, const uint32_t lowerIndex) {
        if (!history) return;
        callSinceNs.store(steadyNanoseconds(std::chrono::steady_clock::now()), std::memory_order_relaxed);
        callLower.store(lowerIndex, std::memory_order_relaxed);
        callOp.store(op, std::memory_order_release);
    }
    void endCall() {
        if (!history) return;
        callOp.store(lowerOpNone, std::memory_order_release);
    }
    // Caller holds mutex. Records one finished lower call, only when history is set.
    void noteLower(const uint8_t op, const VkSwapchainKHR swapchain, const uint32_t lowerIndex,
            const VkResult result, const uint64_t source, const int64_t startNs, const int64_t endNs) {
        if (!history) return;
        lower[lowerNext++ % lowerCount] = LowerRecord{
            .startNs = startNs, .endNs = endNs, .tail = tailNext, .swapchain = handleBits(swapchain),
            .source = source, .result = static_cast<int32_t>(result), .lowerIndex = lowerIndex, .op = op,
        };
    }
    // Caller holds mutex. Runs one synchronous present through `present`. With history set it
    // is noted as lowerOpPresentSync, with the first image of info (none when info has no image).
    template<typename Present>
    VkResult presentSyncLocked(const VkPresentInfoKHR& info, Present&& present) {
        if (!history) return present();
        const bool hasImage = info.swapchainCount > 0;
        const VkSwapchainKHR swapchain = hasImage ? info.pSwapchains[0] : VK_NULL_HANDLE;
        const uint32_t lowerIndex = hasImage ? info.pImageIndices[0] : UINT32_MAX;
        const auto started = std::chrono::steady_clock::now();
        beginCall(lowerOpPresentSync, lowerIndex);
        const VkResult result = present();
        endCall();
        noteLower(lowerOpPresentSync, swapchain, lowerIndex, result, 0,
            steadyNanoseconds(started), steadyNanoseconds(std::chrono::steady_clock::now()));
        return result;
    }

    // Synchronous outputs use the exact same queue as the retained tail.
    // CPU call ordering across different queues is not present ordering.
    VkResult presentNow(PFN_vkQueuePresentKHR present, const VkPresentInfoKHR& info) {
        const std::lock_guard lock(mutex);
        return presentSyncLocked(info, [&] { return present(queue, &info); });
    }
};

// Submits on the private queue and, when the tail timeline exists, also signals
// it with the next value. The caller holds q.mutex, which keeps the tail values in
// submission order. tailSubmitted advances only after VK_SUCCESS, so an acquire that
// waits it waits a value whose signal was already submitted. The pNext chain must be
// empty or one VkTimelineSemaphoreSubmitInfo with no pNext. Any other chain is
// submitted unchanged, without the tail.
// With q.history set, a tailed submit that returns VK_SUCCESS also records its tail value,
// tag and wait count. An untailed submit records nothing, because it has no tail value.
inline VkResult submitPrivate(DeferredPresentQueue& q, const PFN_vkQueueSubmit submit,
        const VkSubmitInfo& info, const VkFence fence, const SubmitTag& tag = {}) {
    if (q.tail == VK_NULL_HANDLE) return submit(q.queue, 1, &info, fence);
    const VkTimelineSemaphoreSubmitInfo* original = nullptr;
    if (info.pNext) {
        if (static_cast<const VkBaseInStructure*>(info.pNext)->sType !=
                VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO)
            return submit(q.queue, 1, &info, fence);
        original = static_cast<const VkTimelineSemaphoreSubmitInfo*>(info.pNext);
        // A signal value count must be zero or equal the signal count (VUID-03245).
        if (original->pNext || (original->signalSemaphoreValueCount != 0 &&
                original->signalSemaphoreValueCount != info.signalSemaphoreCount))
            return submit(q.queue, 1, &info, fence);
    }
    // A worker copy has at most two signals plus the tail. Even an emergency
    // drain after host allocation failure must be able to append its tail.
    if (info.signalSemaphoreCount == UINT32_MAX) return VK_ERROR_OUT_OF_HOST_MEMORY;
    const uint32_t signalCount = info.signalSemaphoreCount + 1;
    std::array<VkSemaphore, 3> localSignals{};
    std::array<uint64_t, 3> localValues{};
    std::vector<VkSemaphore> extraSignals;
    std::vector<uint64_t> extraValues;
    if (signalCount > localSignals.size()) {
        extraSignals.resize(signalCount);
        extraValues.resize(signalCount);
    }
    auto* signals = extraSignals.empty() ? localSignals.data() : extraSignals.data();
    auto* values = extraValues.empty() ? localValues.data() : extraValues.data();
    if (info.signalSemaphoreCount)
        std::copy_n(info.pSignalSemaphores, info.signalSemaphoreCount, signals);
    if (original && original->signalSemaphoreValueCount != 0)
        std::copy_n(original->pSignalSemaphoreValues, info.signalSemaphoreCount, values);
    const uint64_t next = q.tailNext + 1;
    signals[info.signalSemaphoreCount] = q.tail;
    values[info.signalSemaphoreCount] = next;
    // Wait values are kept as they were. Binary waits have no value, so a chain
    // that had none uses an empty wait value list.
    const VkTimelineSemaphoreSubmitInfo timeline{
        .sType = VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO,
        .pNext = nullptr,
        .waitSemaphoreValueCount = original ? original->waitSemaphoreValueCount : 0u,
        .pWaitSemaphoreValues = original ? original->pWaitSemaphoreValues : nullptr,
        .signalSemaphoreValueCount = signalCount,
        .pSignalSemaphoreValues = values,
    };
    VkSubmitInfo tailed = info;
    tailed.pNext = &timeline;
    tailed.signalSemaphoreCount = signalCount;
    tailed.pSignalSemaphores = signals;
    const VkResult result = submit(q.queue, 1, &tailed, fence);
    if (result == VK_SUCCESS) {
        q.tailNext = next;
        q.tailSubmitted.store(next, std::memory_order_release);
        if (q.history) {
            q.recent[q.recentNext++ % q.recentCount] = {
                next, tag.kind, tag.applicationIndex, tag.lowerIndex, tag.reason, tag.source,
                info.waitSemaphoreCount, fence};
        }
    }
    return result;
}
}

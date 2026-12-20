/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include "generated_frame_plan.hpp"
#include "swapchain/batch_phase.hpp"
#include "swapchain/copy_phase.hpp"
#include "swapchain/commit_timing.hpp"
#include "swapchain/onscreen_ids.hpp"
#include "swapchain/onscreen_watch.hpp"
#include "swapchain/present_marker.hpp"
#include "swapchain/real_present_lead.hpp"
#include "swapchain/release_gate.hpp"
#include "swapchain/reflex_present_attribution.hpp"
#include "swapchain/create_policy.hpp"
#include "swapchain/inline_generation.hpp"
#include "swapchain/retirement.hpp"
#include "present_diagnostics.hpp"

#include <algorithm>
#include <atomic>
#include <array>
#include <cassert>
#include <chrono>
#include <condition_variable>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <functional>
#include <iostream>
#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <thread>
#include <type_traits>
#include <unordered_map>
#include <utility>
#include <vector>
#include <vulkan/vulkan_core.h>

namespace fgvk::layer {

// D7b: what a private submit does, kept with the submit for the stall probe. Kind 0 is the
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
    // D7c: a generated skip's SkipReason (0 = none for other kinds), and the source batch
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
    // D7c: copied from the tag.
    uint8_t reason{0};
    uint64_t source{0};
    uint32_t waits{};
    VkFence fence{};
};

// D7d: the lower-image call a LowerRecord or an in-flight call describes. None (0) is no call.
// Acquires are the lower acquire of a real, of a generated output, and of a synchronous output
// (which runs without queue->mutex). Presents are the lower present of each of the three.
// FI2: an acquire of a real made at its present call on the game queue (see InternalRealCopy::callPrepare).
inline constexpr uint8_t lowerOpNone = 0;
inline constexpr uint8_t lowerOpAcquireReal = 1;
inline constexpr uint8_t lowerOpAcquireGenerated = 2;
inline constexpr uint8_t lowerOpAcquireSync = 3;
inline constexpr uint8_t lowerOpPresentReal = 4;
inline constexpr uint8_t lowerOpPresentGenerated = 5;
inline constexpr uint8_t lowerOpPresentSync = 6;
inline constexpr uint8_t lowerOpAcquireCall = 7;
// D7d: one finished lower acquire or present, with the private queue's tail value at its record.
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
// D7d: nanoseconds since the steady clock's epoch, the clock present_diagnostics uses.
inline int64_t steadyNanoseconds(const std::chrono::steady_clock::time_point time) {
    return std::chrono::duration_cast<std::chrono::nanoseconds>(time.time_since_epoch()).count();
}
// D7d: a handle as an integer, whether the handle type is a pointer or an integer.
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
    bool dmaCapable{};
    bool computeOnly() const { return queue && queue == realCopyQueue; }
    std::mutex mutex;
    // F10: set by the first failed host acquire signal (ImportSemaphoreFdKHR). It is never
    // cleared, so the device uses the queued acquire from then on.
    std::atomic<bool> hostAcquireDisabled{false};
    // F9c: a timeline that every tailed submit on `queue` signals with its next value (copies,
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
    // D7d: the lower call in flight, readable without mutex by the stall probe. callOp is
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

    // D7d: the in-flight call. Both are no-ops unless history is set.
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
    // D7d: caller holds mutex. Records one finished lower call, only when history is set.
    void noteLower(const uint8_t op, const VkSwapchainKHR swapchain, const uint32_t lowerIndex,
            const VkResult result, const uint64_t source, const int64_t startNs, const int64_t endNs) {
        if (!history) return;
        lower[lowerNext++ % lowerCount] = LowerRecord{
            .startNs = startNs, .endNs = endNs, .tail = tailNext, .swapchain = handleBits(swapchain),
            .source = source, .result = static_cast<int32_t>(result), .lowerIndex = lowerIndex, .op = op,
        };
    }
    // D7d: caller holds mutex. Runs one synchronous present through `present`. With history set it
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

// F9c: submits on the private queue and, when the tail timeline exists, also signals
// it with the next value. The caller holds q.mutex, which keeps the tail values in
// submission order. tailSubmitted advances only after VK_SUCCESS, so an acquire that
// waits it waits a value whose signal was already submitted. The pNext chain must be
// empty or one VkTimelineSemaphoreSubmitInfo with no pNext. Any other chain is
// submitted unchanged, without the tail.
// D7b: with q.history set, a tailed submit that returns VK_SUCCESS also records its tail value,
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

// One bounded source batch, with at most four generated outputs and its real.
// The worker owns values, never caller arrays, pNext pointers, a Swapchain or Vulkan
// wrappers. All binary signals are submitted before admission. The next
// source batch joins before resource reuse or reporting actual lower errors.
class DeferredPresent {
public:
    using Clock = std::chrono::steady_clock;
    static constexpr size_t capacity = GeneratedFramePlan::capacity + 1;
    static constexpr uint32_t maxCopyImages = 8;
    // Why a call presented no image. None for every presented output. GiveUp is reserved
    // by the F7 taxonomy: a generated output whose give-up window ends with no lower image
    // is Acquire, so no worker path produces GiveUp today.
    // Mailbox means a newer batch was ready before this one started.
    enum class SkipReason { None, Readiness, Stopping, Expedite, GiveUp, Acquire, Mailbox, Error };

    // D7c: the name of a SkipReason value in the stall probe, in enum order.
    static const char* skipReasonName(const uint8_t reason) {
        static constexpr std::array<const char*, 8> names{
            "none", "readiness", "stopping", "expedite", "giveup", "acquire", "mailbox", "error"};
        static_assert(names.size() == static_cast<size_t>(SkipReason::Error) + 1);
        return reason < names.size() ? names[reason] : "unknown";
    }

    // Diagnostics only: what a generated output was rendered for. No default member
    // initialisers: the defaulted `= {}` arguments below need the type complete here.
    struct OutputIdentity {
        uint64_t backendFrame;
        double phase;
    };
    struct AcquireBounds {
        uint32_t pendingNs{}, readyNs{};
        bool attached{};
    };
    struct Call {
        VkResult result{VK_SUCCESS};
        Clock::time_point started{}, finished{};
        Clock::time_point scheduled{};
        // RP1: a real's applied present lead, stored as a negative offset.
        Clock::duration offset{};
        uint32_t imageIndex{};
        VkSwapchainKHR swapchain{};
        bool generated{}, copyChecked{};
        VkResult copyStatus{VK_NOT_READY};
        Clock::time_point copySampledAt{};
        Clock::time_point copyAcquireReturned{}, copySubmitStarted{}, copySubmitReturned{};
        uint32_t copyPhaseNs{};
        uint32_t meteringFeedback{};
        uint8_t meteringFrames{};
        bool meteringNoWait{};
        AcquireBounds copyAcquireBounds{};
        Clock::time_point enqueued{}, queueLockStarted{}, queueLockAcquired{};
        bool readinessChecked{};
        Clock::time_point readinessStarted{}, readinessFinished{}, readinessDeadline{};
        VkResult readinessResult{VK_NOT_READY};
        VkQueue outputQueue{};
        VkSemaphore presentWait{};
        // A skipped output presented no image and has no output record.
        bool skipped{};
        // Only set if even the emergency drain could not enqueue a fence signal.
        VkFence unsubmittedRenderFence{}, unsubmittedPresentFence{};
        // Set wherever skipped is set. Mailbox also identifies a replaced presentation.
        SkipReason skipReason{SkipReason::None};
        // Count asynchronous copies only after their presented/skipped outcome.
        bool workerCopy{};
        // Diagnostics only: the first call of a batch whose readiness succeeded
        // only through the late-readiness extension.
        bool lateReadiness{};
        // Diagnostics only: the batch's limiter arrival, on its first call and only
        // when the pacing profile is enabled. Other calls keep the epoch.
        Clock::time_point arrival{};
        // Diagnostics only (F9b): the real was lower-prepared before its deadline.
        bool internalPrepared{};
        // FI2: the real was copied at its present call on the game queue. Such a real is not a worker copy.
        bool callPrepared{};
        bool generatedPrepared{};
        // Diagnostics only (D6, pacing profile): the longest worker call made under
        // queue->mutex for this output, by kind. Zero without the profile.
        uint64_t lockAcquireNs{}, lockSubmitNs{}, lockPresentNs{};
        // Diagnostics only (pacing profile): the output's identity and the lower present it made.
        uint64_t backendFrame{}, presentId{}, feedback{};
        // GP1, diagnostics only: the application's own present ID for a real (0 otherwise).
        uint64_t appPresentId{};
        // PT4, diagnostics only: the VK_EXT_present_timing request this output forwarded, zero when none. The kind is 0 none,
        // 1 the application's request as written, 2 PT1 relative split real, 3 PT1 relative generated share, 4 PT2 absolute
        // generated (see OutputObservation for kind 5).
        uint64_t timingTarget{}, timingDomainId{};
        uint32_t timingFlags{}, timingStage{};
        uint8_t timingKind{};
        double phase{};
        // Early transport submission must never pull the next slot forward.
        bool timedCommit{};
        [[nodiscard]] Clock::time_point startedUnsnapped() const {
            return timedCommit ? std::max(started, scheduled) : started;
        }
        // The start with any real present lead taken back.
        [[nodiscard]] Clock::time_point unmovedStart() const { return startedUnsnapped() - offset; }
    };
    struct Completion : Call {
        bool fenceHandled{};
        uint64_t source{};
        std::array<Call, capacity> calls{};
        size_t count{};
        Clock::duration readinessShift{};
        Clock::time_point readyAt{};
        Clock::duration slack{};
        bool readinessMiss{};
        // Diagnostics only: output spacing of the batch.
        Clock::duration outputInterval{};
        // The batch started at its own readiness (Readiness::justInTime). Its readiness shift is
        // not carried into the planned phase of the next batch.
        bool justInTime{};
        // BH2: the batch took the phase-locked hold (Readiness::batchHold), just in time or not.
        bool held{};
        // Diagnostics only: the batch's start minus its readiness, from the phase lock. Zero for
        // a batch that took no hold and for a readiness miss.
        Clock::duration batchPhaseHold{};
        // Presented generated outputs whose following real output in the same batch
        // started less than outputInterval/2 after the generated start.
        [[nodiscard]] size_t compressedGeneratedPairs() const {
            size_t pairs{};
            for (size_t i = 0; i < count; ++i) {
                const Call& generatedCall = calls[i];
                if (!generatedCall.generated || generatedCall.skipped) continue;
                for (size_t j = i + 1; j < count; ++j) {
                    if (calls[j].generated) continue;
                    pairs += !calls[j].skipped &&
                        calls[j].started - generatedCall.started < outputInterval / 2;
                    break;
                }
            }
            return pairs;
        }
    };
    struct Readiness {
        VkDevice device{};
        VkSemaphore semaphore{};
        uint64_t value{};
        PFN_vkWaitSemaphoresKHR wait{};
        Clock::time_point deadline{Clock::time_point::max()};
        // Limit the planned slots for a release-gated batch. A real output
        // keeps at least a quarter output interval after a late generated present.
        Clock::time_point latestOutput{Clock::time_point::max()};
        // An overlapping batch may keep outputting while newer batches are
        // admitted. Its first planned slot can chain from the previous batch's
        // last output, and late readiness gets one bounded extension.
        bool overlap{};
        // Just in time: released batches with low_latency or batch_hold, and detached ready batches with
        // low_latency or batch_hold (BH3). The first output starts at a phase-locked time just after the batch's
        // readiness. With batch hold, the phase lock sets the start. Without it, an early batch can
        // spread its timing across the generated slots (see run()).
        bool justInTime{};
        // batch_hold: the phase lock adds its 2 ms margin to the batch's start, just in time or not.
        bool batchHold{false};
        bool acquireAtDeadline{};
        // TF1: FIFO with late acquire keeps every output in order; a generated output waits for its lower image.
        // trueFifo (FIFO only) also drives the game hold.
        bool trueFifo{};
        // TF2: a generated output waits for its lower image instead of giving up or expediting, in every present mode.
        bool waitForImage{};
        // IMMEDIATE, MAILBOX and FIFO_LATEST_READY can replace an unstarted batch.
        bool mailbox{};
        unsigned commitLeadUs{};
        Clock::duration outputInterval{};
        // Diagnostics only: limiter arrival of the batch. Set only with the pacing profile.
        Clock::time_point arrival{};
        // Optional profiling only: observe existing final-copy completion
        // without waiting or changing presentation/readiness policy.
        VkFence copyFence{};
        PFN_vkGetFenceStatus copyStatus{};
        // Optional observation owns its surface-level diagnostic state. No
        // borrowed Swapchain state or application arrays reach the worker.
        std::shared_ptr<void> observer;
        VkResult (*observe)(void*, PFN_vkQueuePresentKHR, VkQueue,
            const VkPresentInfoKHR&, uint64_t, uint64_t, bool, uint64_t*){};
        uint64_t context{}, source{};
        bool trace{};
        // Diagnostics only: the pacing profile is enabled, so the worker measures its
        // queue-lock holds (D6). Without it the worker reads no extra clocks.
        bool profile{};
        CopyPhase copyPhase{};
    };
    struct CompletionWait {
        Clock::duration waited{};
        Clock::time_point finished{};
    };
    // The generated image is acquired by the worker before its output. Eligible
    // internal overlap jobs try early; other jobs acquire at their deadline.
    // staged is signalled by the render slot's staging copy on the game queue and
    // is waited exactly once, by the worker's copy or skip. copies[k] is a
    // pre-recorded, resubmittable copy from the slot destination image into swapchain
    // image k and signals presentWaits[k] and continuation. On a skip an empty
    // submit waits staged and signals continuation and fence, so the real present
    // and the render slot never wait on an unsignalled object.
    struct AcquireProbe {
        VkFence fence{};
        PFN_vkGetFenceStatus status{};
        PFN_vkResetFences reset{};
        bool used{};

        VkFence prepare(const VkDevice device) {
            if (used) {
                if (status(device, fence) != VK_SUCCESS || reset(device, 1, &fence) != VK_SUCCESS)
                    return VK_NULL_HANDLE;
                used = false;
            }
            return fence;
        }

        void sample(const VkDevice device, const Clock::time_point acquired, AcquireBounds& bounds) const {
            if (!bounds.attached || acquired == Clock::time_point{} || bounds.readyNs != 0) return;
            const auto before = Clock::now();
            const auto result = status(device, fence);
            if (result != VK_SUCCESS && result != VK_NOT_READY) return;
            const auto at = result == VK_SUCCESS ? Clock::now() : before;
            const auto elapsed = std::chrono::duration_cast<std::chrono::nanoseconds>(at - acquired).count();
            if (elapsed <= 0 || elapsed > UINT32_MAX) return;
            if (result == VK_SUCCESS)
                bounds.readyNs = static_cast<uint32_t>(elapsed);
            else
                bounds.pendingNs = static_cast<uint32_t>(elapsed);
        }
    };
    struct GeneratedCopy {
        VkDevice device{};
        PFN_vkAcquireNextImageKHR acquire{};
        PFN_vkQueueSubmit submit{};
        VkSemaphore acquireSemaphore{};
        VkSemaphore staged{};
        // Optional. The signal of the previous generated copy or skip of the same batch; this job's copy or skip waits it exactly once, so copies of one batch execute in order.
        VkSemaphore preceding{};
        VkSemaphore continuation{};
        // Optional: only the last generated output of a batch carries the render slot fence.
        VkFence fence{};
        AcquireProbe* acquireProbe{};
        uint32_t imageCount{};
        std::array<VkCommandBuffer, maxCopyImages> copies{};
        std::array<VkSemaphore, maxCopyImages> presentWaits{};
        Clock::duration giveUp{};
        // S2: only Fixed FG with internal application images may prepare early.
        bool internalImages{};
        enum class Metering : uint8_t { Off, CpuPaced, DriverPaced };
        Metering metering{};
        bool computeTransfer{};
    };
    // The real output of an internal application image. The worker polls for a
    // lower image at its deadline unless a newer batch replaces it. The callbacks get
    // owner.get(); this header names no swapchain or wrapper type. Each callback
    // runs with DeferredPresentQueue::mutex held and never sleeps.
    //   tryAcquire: non-blocking lower acquire. Returns VK_SUCCESS with the index,
    //     VK_NOT_READY/VK_TIMEOUT to retry, or an error to abandon. XH2a: poll may be null. When set, it
    //     receives the LowerPoll reason of every return (Acquired on success, see tryAcquireLowerLocked).
    //   submit: copies the application image into the lower image, waiting
    //     continuation, and returns the semaphore the presentation waits.
    //   abandon: frees the application image without presenting, after continuation.
    //     A null continuation means the preceding generated signal was never submitted.
    // FI2: callPrepare copies the image on the game queue (callQueue, of family callFamily) inside the present call. It is
    // tried once, while admission holds the job back, and only when callBudget leaves room for one more call-held
    // output (inlineCallHoldFits). It runs with queue->mutex held by a try-lock, so it never waits for the worker. It
    // returns VK_SUCCESS with the lower index and presentWait when the copy was submitted. *consumed is set when the
    // application image is taken, which is also a submit error that freed it. Any other result leaves the image for the
    // worker, and admission then queues the job as usual. A consumed job is queued in every case, so the image is never
    // handed to the worker and to the call. The outputs prepared, preparedLower, preparedWait and preparedError are set
    // by admission. A preparedError below zero settles the job as an Error skip, and nothing is presented.
    struct InternalRealCopy {
        std::shared_ptr<void> owner;
        VkResult (*tryAcquire)(void* owner, uint32_t* lowerIndex, LowerPoll* poll) = nullptr;
        VkResult (*submit)(void* owner, VkQueue queue, uint32_t applicationIndex,
            uint32_t lowerIndex, VkSemaphore continuation, VkSemaphore* presentWait) = nullptr;
        VkResult (*abandon)(void* owner, VkQueue queue, uint32_t applicationIndex,
            VkSemaphore continuation) = nullptr;
        // An invalid swapchain takes the prepared wait and fence. On rejection,
        // drained reports whether their release was queued. VK_SUCCESS leaves both
        // for the lower present.
        VkResult (*rejectPrepared)(void* owner, VkSemaphore copied, VkFence fence, bool& drained) = nullptr;
        uint32_t applicationIndex{};
        VkResult (*callPrepare)(void* owner, VkQueue callQueue, uint32_t callFamily, uint32_t applicationIndex,
            VkSemaphore continuation, uint32_t* lowerIndex, VkSemaphore* presentWait, bool* consumed) = nullptr;
        VkQueue callQueue{};
        uint32_t callFamily{};
        uint32_t callBudget{};
        bool prepared{};
        uint32_t preparedLower{};
        VkSemaphore preparedWait{};
        VkResult preparedError{VK_SUCCESS};
    };

    // Keep absolute slots through ordinary wake lateness; rephase a start
    // over half a slot late. Adding every wake or lower-call duration to the
    // next slot would gradually slow a continuous source/output clock.
    static Clock::time_point nextOutputDeadline(Clock::time_point requested,
            Clock::time_point previousRequested, Clock::time_point previousStarted) {
        const auto interval = std::max(Clock::duration{}, requested - previousRequested);
        return previousStarted > previousRequested + interval / 2
            ? std::max(requested, previousStarted + interval) : requested;
    }
    // ES1: the floor after a copied or direct generated output keeps that output's absolute slot plus the output
    // interval, through ordinary wake lateness. A start over half a slot late rephases the floor, as nextOutputDeadline
    // does. Both times are unmoved, so a previous output's own correction is taken back.
    static Clock::time_point copyTailFloor(Clock::time_point previousScheduled,
            Clock::time_point previousStarted, Clock::duration interval) {
        return (previousStarted > previousScheduled + interval / 2 ? previousStarted : previousScheduled) + interval;
    }
    // Decide once after the batch readiness wait. A newer batch finishing later cannot
    // interrupt a batch that has started. Already acquired lower images must still present.
    // FIFO and FIFO_RELAXED never set mailbox.
    static bool mailboxDrop(bool mailbox, bool stale) {
        return mailbox && stale;
    }

    // On terminal allocation failure the private-image owner stops acquisition and
    // tracks the emergency drain on its existing release timeline until destruction.
    using FailureDrain = std::function<VkResult(VkResult, std::span<const VkSemaphore>, VkFence)>;
    // submit is the device's vkQueueSubmit. X3 uses it to signal an application present fence
    // when the job that carries the fence ends skipped. Production callers always pass it.
    DeferredPresent(std::shared_ptr<DeferredPresentQueue> queue,
            PFN_vkQueuePresentKHR present, VkDevice device = VK_NULL_HANDLE,
            PFN_vkQueueSubmit submit = nullptr, FailureDrain drain = {}, VkQueue direct = VK_NULL_HANDLE) :
            device(device), queue(std::move(queue)), outputQueue(direct), present(present), queueSubmit(submit),
            failureDrain(std::move(drain)),
            worker() {
        worker = std::thread([this] { run(); });
    }
    DeferredPresent(const DeferredPresent&) = delete;
    DeferredPresent& operator=(const DeferredPresent&) = delete;
    ~DeferredPresent() {
        // Preserve the deadline and submit the retained image before teardown.
        static_cast<void>(finish(UINT64_MAX));
        {
            const std::lock_guard lock(mutex);
            stopping = true;
        }
        changed.notify_one();
        worker.join();
        if (registeredSwapchain) {
            const std::lock_guard lock(deliveriesMutex());
            const DeliveryKey key{device, registeredSwapchain};
            const auto found = deliveries().find(key);
            if (found != deliveries().end() && found->second == delivery)
                deliveries().erase(found);
        }
    }

    // A successful application present may still be retained by this worker.
    // The lower wait API may only see an ID after its lower present returned.
    // Join that handoff on any calling thread, then let the driver perform
    // the actual presentation wait with the remainder of the caller's budget.
    // completionPacing false (framegen-vulkan's own probe polls) leaves the
    // newest record's completion pacing to the application's waits.
    // GP1: `wait` takes (lower ID, timeout). Outside the on-screen gate the lower ID is `id`
    // itself; with the gate it is the translation of `id` (see resolveOnScreenId).
    template<typename Wait>
    static VkResult waitForPresent(VkDevice device, VkSwapchainKHR swapchain,
            uint64_t id, uint64_t timeout, Wait&& wait, const bool completionPacing = true) {
        const auto started = Clock::now();
        const uint64_t budget = timeout;
        std::shared_ptr<Delivery> delivery;
        {
            const std::lock_guard lock(deliveriesMutex());
            const auto found = deliveries().find({device, swapchain});
            if (found != deliveries().end()) delivery = found->second;
        }
        std::shared_ptr<OnScreenIds> onScreen = id && OnScreenRegistry::anyActive()
            ? OnScreenRegistry::find({handleBits(device), handleBits(swapchain)}) : nullptr;
        if (!delivery || !id) {
            uint64_t lowerId = id;
            if (onScreen && !resolveOnScreenId(*onScreen, delivery.get(), id, started, budget, lowerId))
                return VK_TIMEOUT;
            return wait(lowerId, timeout);
        }
        bool waitedForDelivery{};
        {
            std::unique_lock lock(delivery->mutex);
            // An ID with no record was never identified by this worker, or its record was
            // delivered and dropped: the driver answers for it.
            const auto delivered = [&] {
                const size_t index = delivery->indexOf(id);
                return index == delivery->recordCount || delivery->records[index].submitted;
            };
            if (!delivered()) {
                if (!timeout) return VK_TIMEOUT;
                waitedForDelivery = true;
                if (timeout == UINT64_MAX) delivery->changed.wait(lock, delivered);
                else {
                    const auto budget = std::chrono::nanoseconds(std::min<uint64_t>(timeout, INT64_MAX));
                    const auto remaining = std::max(Clock::duration{}, budget - (Clock::now() - started));
                    if (!delivery->changed.wait_for(lock, remaining, delivered)) return VK_TIMEOUT;
                }
            }
            const size_t index = delivery->indexOf(id);
            if (index < delivery->recordCount && delivery->records[index].result < 0)
                return delivery->records[index].result;
            // A replacement is itself a terminal outcome. Never send its missing ID to
            // the driver or count it as a successful display feedback probe.
            if (delivery->settledLocally(id)) return completionPacing ? VK_SUCCESS : VK_TIMEOUT;
        }
        const auto deliveryWait = Clock::now() - started;
        if (timeout != UINT64_MAX) {
            const auto elapsed = std::chrono::duration_cast<std::chrono::nanoseconds>(Clock::now() - started).count();
            timeout -= std::min(timeout, static_cast<uint64_t>(std::max<int64_t>(0, elapsed)));
        }
        uint64_t lowerId = id;
        if (onScreen && !resolveOnScreenId(*onScreen, delivery.get(), id, started, budget, lowerId))
            return VK_TIMEOUT;
        const auto result = wait(lowerId, timeout);
        if (result == VK_SUCCESS || result == VK_SUBOPTIMAL_KHR) {
            const std::lock_guard lock(delivery->mutex);
            delivery->confirmThrough(id);
            if (!completionPacing) return result;
            const size_t index = delivery->indexOf(id);
            // Completion pacing follows the newest record only, the latest real.
            if (index < delivery->recordCount && index + 1 == delivery->recordCount) {
                if (!delivery->waitFinished) {
                    delivery->waitFinished = true;
                    delivery->waitFinishedAt = Clock::now();
                }
                if (waitedForDelivery) {
                    delivery->waitObserved = true;
                    delivery->completionDelay = std::min(delivery->records[index].workerWait, deliveryWait);
                }
            }
        }
        return result;
    }

    void applicationAcquire() {
        const std::lock_guard lock(delivery->mutex);
        if (!delivery->waitFinished) delivery->acquiredBeforeWait = true;
    }
    CompletionWait takeCompletionPacingWait() {
        const std::lock_guard lock(delivery->mutex);
        if (!delivery->waitObserved || !delivery->waitFinished || delivery->acquiredBeforeWait || delivery->delayTaken)
            return {};
        delivery->delayTaken = true;
        return {delivery->completionDelay, delivery->waitFinishedAt};
    }

    // Open one source batch, or a newer one while every pending batch is sealed and
    // overlappable, the ring has a free slot, and the completion queue has an entry
    // for every pending batch plus this one. Each admitted image's
    // binary signal must already be submitted. The producer seals on every
    // return/exception path.
    bool beginBatch(size_t limit, Readiness readiness) {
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
    bool beginBatch(size_t limit) { return beginBatch(limit, Readiness{}); }
    void closeBatch() {
        {
            const std::lock_guard lock(mutex);
            if (count) batches[slotAt(count - 1)].open = false;
            retireFinishedHeadsLocked();
        }
        changed.notify_all();
    }

    // GP1: the lower ID owner and watcher of an active on-screen gate; both null otherwise. Set once,
    // before the first job is admitted (the admission lock orders it before the worker reads it).
    void setOnScreen(OnScreenIds* ids, OnScreenWatch* watch) {
        this->onScreenIds = ids;
        this->onScreenWatch = watch;
    }
    // Set the driver markers before admitting the first job.
    void setReflexMarkers(const ReflexMarkerSink sink) {
        this->reflexMarkers = sink;
    }
    // Only fixed-size metadata is admitted. Copy every scalar before returning
    // to the application; unknown nodes and caller-owned result arrays stay
    // synchronous. The same parser is used for policy and actual admission.
    [[nodiscard]] static bool supportsChain(const void* chain) {
        return snapshotChain(chain).has_value();
    }
    // The generated frame may start a metered pair only if the caller has
    // supplied neither a metering request nor a presentation target.
    [[nodiscard]] static bool canMeterPair(const void* chain) {
        const auto metadata = snapshotChain(chain);
        if (!metadata || metadata->hasMetering) return false;
#if defined(VK_EXT_present_timing)
        // VKD3D can request feedback with a zero target. Its real keeps that request.
        if (metadata->hasTiming && metadata->timing.targetTime != 0) return false;
#endif
        return true;
    }
    // identity is diagnostics only: the backend frame and the interpolation position of a generated output.
    bool enqueue(const VkPresentInfoKHR& info, Clock::time_point deadline, bool generated = false,
            OutputIdentity identity = {}, bool directGenerated = false, uint64_t reflexPresentId = 0,
            const Readiness* implicitReadiness = nullptr) {
        return admit(info, deadline, generated, nullptr, identity, directGenerated, reflexPresentId, nullptr,
            implicitReadiness);
    }
    // The producer is serialized by the swapchain owner. Allow one retained
    // producer-acquired lower image in addition to the worker's current image.
    [[nodiscard]] bool canPreacquireGenerated() const {
        const std::lock_guard lock(mutex);
        for (size_t i = 0; i < count; ++i) {
            const auto& batch = batches[slotAt(i)];
            for (size_t j = batch.consumed; j < batch.produced; ++j)
                if (batch.jobs[j].directGenerated) return false;
        }
        return true;
    }
    // FI2, caller holds mutex: the pending outputs that hold a lower image taken at the present call, a direct generated
    // output or a call-prepared real. Each counts from its admission until the worker has presented or settled it.
    [[nodiscard]] size_t callHeldLocked() const {
        size_t held = 0;
        for (size_t i = 0; i < count; ++i) {
            const auto& batch = batches[slotAt(i)];
            for (size_t j = batch.consumed; j < batch.produced; ++j)
                held += batch.jobs[j].directGenerated || batch.jobs[j].internal.prepared ? 1 : 0;
        }
        return held;
    }
    [[nodiscard]] size_t callHeldOutputs() const {
        const std::lock_guard lock(mutex);
        return callHeldLocked();
    }
    // XH2a: the worker's real polls that found no lower image, and the longest real wait, since the last take, for the pacing
    // profile's window (see WorkerRealPollCounts).
    [[nodiscard]] WorkerRealPollCounts takeWorkerRealPollCounts() noexcept {
        WorkerRealPollCounts counts;
        counts.fence = workerRealPollFence.exchange(0, std::memory_order_relaxed);
        counts.acquire = workerRealPollAcquire.exchange(0, std::memory_order_relaxed);
        counts.error = workerRealPollError.exchange(0, std::memory_order_relaxed);
        counts.waitMaxUs = workerRealWaitMaxUs.exchange(0, std::memory_order_relaxed);
        return counts;
    }
    // PT1: the relative-target counts since the last take, for the pacing profile's window (see TimingRelativeCounts). The last
    // targets are read, not taken, so a take with no forwarded target keeps the last one for the window that gets it.
    [[nodiscard]] TimingRelativeCounts takeTimingRelativeCounts() noexcept {
        TimingRelativeCounts counts;
        counts.real = timingRelativeReal.exchange(0, std::memory_order_relaxed);
        counts.generated = timingRelativeGenerated.exchange(0, std::memory_order_relaxed);
        counts.realLastNs = timingRelativeRealLastNs.load(std::memory_order_relaxed);
        counts.generatedLastNs = timingRelativeGeneratedLastNs.load(std::memory_order_relaxed);
        return counts;
    }
    // PT2: the absolute-target counts since the last take, for the pacing profile's window (see TimingAbsoluteCounts). The last
    // share is read, not taken, as takeTimingRelativeCounts does.
    [[nodiscard]] TimingAbsoluteCounts takeTimingAbsoluteCounts() noexcept {
        TimingAbsoluteCounts counts;
        counts.generated = timingAbsoluteGenerated.exchange(0, std::memory_order_relaxed);
        counts.generatedLeadNs = timingAbsoluteGeneratedLeadNs.load(std::memory_order_relaxed);
        counts.appRelative = timingAppRelative.exchange(0, std::memory_order_relaxed);
        counts.appAbsolute = timingAppAbsolute.exchange(0, std::memory_order_relaxed);
        counts.appZero = timingAppZero.exchange(0, std::memory_order_relaxed);
        return counts;
    }
    // The real output of an internal application image. Admission matches
    // enqueue. The worker acquires a lower image, copies the application image
    // into it and presents it: the copy is prepared as soon as the worker takes
    // the job when a lower image is free (see prepareInternalReal), otherwise at
    // the deadline (see presentInternalReal). info.pWaitSemaphores[0] is the
    // continuation that copy waits.
    // FP1: outcome, when given, is set where the call copy was attempted (see admit). It is left unchanged otherwise.
    bool enqueueInternalReal(const VkPresentInfoKHR& info, Clock::time_point deadline,
            const InternalRealCopy& copy, OutputIdentity identity = {}, uint64_t reflexPresentId = 0,
            InlineCallOutcome* outcome = nullptr, const Readiness* implicitReadiness = nullptr) {
        return copy.tryAcquire && copy.submit && copy.abandon && copy.owner &&
            admit(info, deadline, false, &copy, identity, false, reflexPresentId, outcome, implicitReadiness);
    }
    // A generated output whose lower acquire/copy belongs to the worker. Only
    // the newest open batch admits it, so the real output follows in that batch.
    bool enqueueGeneratedCopy(VkSwapchainKHR swapchain, const void* chain,
            Clock::time_point deadline, const GeneratedCopy& copy, OutputIdentity identity = {},
            uint64_t reflexPresentId = 0) {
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

    // Timeout follows acquire semantics. A poll never blocks. Completed errors
    // remain the swapchain owner's responsibility, rather than being discarded
    // by another surface or a device-idle request.
    // retainNewest waits only for the batches older than the ones it keeps (see
    // retainedBatchesLocked). Kept batches remain outputting, so their join is
    // left to a later call.
    std::optional<Completion> finish(uint64_t timeoutNs, bool retainNewest = false) {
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
    [[nodiscard]] bool hasCompletion() const {
        const std::lock_guard lock(mutex);
        return completedQueue[0].has_value();
    }
    // TF1b/TF3: true while the worker is behind schedule. TF1b: a due generated output waits for a lower image. TF3: a
    // whole earlier batch is queued with no output presented (updateQueuedLocked). The release gate and the non-gated
    // present wait hold while it is true. The worker updates it under mutex when a batch opens or retires, when an
    // output starts waiting for its lower image or finishes, and clears it before an idle wait and on stop.
    [[nodiscard]] std::shared_ptr<FifoBehind> behindFlag() const { return behind; }
    // Any admitted batch not yet joined, including one that is still outputting.
    [[nodiscard]] bool pending() const {
        const std::lock_guard lock(mutex);
        return count > 0;
    }
    // Every pending batch is sealed and overlappable, so they may keep outputting
    // while the next source is presented. Admission of a newer batch additionally
    // needs a free slot (see beginBatch).
    [[nodiscard]] bool retainable() const {
        const std::lock_guard lock(mutex);
        return retainableLocked();
    }
    // All overlap slots are pending. The next source's render slot is then the
    // one of the oldest batch, which must be joined before that slot is reused.
    [[nodiscard]] bool overlapRingFull() const {
        const std::lock_guard lock(mutex);
        return count == slots;
    }
    [[nodiscard]] bool newestOpen() const {
        const std::lock_guard lock(mutex);
        return newestOpenLocked();
    }
    // A synchronous output must wait for every older batch still outputting.
    [[nodiscard]] bool olderBatchPending() const {
        const std::lock_guard lock(mutex);
        return count > (newestOpenLocked() ? size_t{1} : size_t{0});
    }

    // Acquire accesses the same swapchain as the worker. Only poll under this
    // lock: waiting for an image while holding it could prevent the worker
    // from returning the retained image. Contention takes the ordinary join
    // path, without blocking a timeout-zero caller on the queue mutex.
    // FP1: missed, when given, is set to whether the try-lock failed, which is the only way this returns NOT_READY
    // without a driver call.
    template<typename Acquire>
    VkResult pollAcquire(Acquire&& acquire, bool* const missed = nullptr) {
        const std::unique_lock lock(queue->mutex, std::try_to_lock);
        if (missed) *missed = !lock.owns_lock();
        return lock.owns_lock() ? acquire() : VK_NOT_READY;
    }

    // Image pressure needs one available image, not an expedited drain of
    // every future output. Poll under the shared lock; compositor releases
    // need not notify this worker, so also retry after a bounded sleep.
    template<typename Acquire>
    VkResult waitAcquire(uint64_t timeoutNs, Acquire&& acquire) {
        const auto started = Clock::now();
        const auto budget = std::chrono::nanoseconds(std::min<uint64_t>(timeoutNs, INT64_MAX));
        for (;;) {
            {
                const std::lock_guard lock(mutex);
                for (const auto& completed : completedQueue)
                    if (completed && completed->result < 0) return completed->result;
                for (size_t offset = 0; offset < count; ++offset)
                    if (batches[slotAt(offset)].aggregate.result < 0)
                        return batches[slotAt(offset)].aggregate.result;
            }
            const auto result = this->pollAcquire(acquire);
            if (result != VK_NOT_READY && result != VK_TIMEOUT) return result;
            if (!timeoutNs) return result;
            auto sleep = Clock::duration{std::chrono::microseconds{250}};
            if (timeoutNs != UINT64_MAX) {
                const auto elapsed = Clock::now() - started;
                if (elapsed >= budget) return VK_TIMEOUT;
                sleep = std::min(sleep, budget - elapsed);
            }
            std::unique_lock lock(mutex);
            changed.wait_for(lock, sleep);
        }
    }

private:
    // XH2a: one worker real's polls for a lower image, kept by presentInternalReal until the real ends. The wait runs from the
    // first poll that found no image to the poll that ends the real: an acquire, an error, or a stop. Worker thread only.
    struct WorkerRealWait {
        size_t polls{}, fence{}, acquire{};
        bool waiting{};
        Clock::time_point started{};
        size_t callHeld{};
    };
    // XH2a, caller holds queue->mutex: notes one poll of a worker real. An acquired poll is not counted, it ends the wait. The
    // other reasons are counted per window with one relaxed add each. The first poll that finds no image starts the wait and
    // records how many outputs already hold an image.
    void notePollLocked(WorkerRealWait& wait, const LowerPoll poll) {
        ++wait.polls;
        switch (poll) {
        case LowerPoll::Acquired: return;
        case LowerPoll::Fence:
            ++wait.fence;
            workerRealPollFence.fetch_add(1, std::memory_order_relaxed);
            break;
        case LowerPoll::Acquire:
            ++wait.acquire;
            workerRealPollAcquire.fetch_add(1, std::memory_order_relaxed);
            break;
        case LowerPoll::Error:
            workerRealPollError.fetch_add(1, std::memory_order_relaxed);
            break;
        }
        if (wait.waiting) return;
        wait.waiting = true;
        wait.started = Clock::now();
        wait.callHeld = callHeldOutputs();
    }
    // XH2a, caller holds queue->mutex: ends a worker real's wait, if it had one. Its length is kept as the window's maximum.
    // A wait over 50 ms is logged, at most once a second. Nothing happens for a real that never waited.
    void finishWorkerRealWait(WorkerRealWait& wait, const Readiness& ready) {
        if (!wait.waiting) return;
        wait.waiting = false;
        const auto now = Clock::now();
        const auto waited = now - wait.started;
        const auto micros = static_cast<size_t>(
            std::max<int64_t>(0, std::chrono::duration_cast<std::chrono::microseconds>(waited).count()));
        size_t seen = workerRealWaitMaxUs.load(std::memory_order_relaxed);
        while (seen < micros && !workerRealWaitMaxUs.compare_exchange_weak(seen, micros, std::memory_order_relaxed)) {}
        if (waited <= std::chrono::milliseconds{50} || now - workerRealLogged < std::chrono::seconds{1}) return;
        workerRealLogged = now;
        std::clog << "framegen-vulkan: worker real waited: source=" << ready.source << " wait_ms="
                  << std::chrono::duration<double, std::milli>(waited).count() << " polls=" << wait.polls
                  << " slot_busy=0 fence=" << wait.fence << " acquire=" << wait.acquire
                  << " parked=0 call_held=" << wait.callHeld << '\n';
    }

    // Test seam only. Production sets stopping in ~DeferredPresent, after every batch
    // has retired, so a test cannot reach a prepared real's wait through the public API.
    friend struct DeferredPresentTestAccess;
    // Identified batches are admitted up to slots at a time, so the registry keeps one
    // record per batch that is still pending or still named by a wait.
    static constexpr size_t slots = 3;
    // One identified batch: the application's IDs for its real, and the worker's outcome.
    struct DeliveryRecord {
        uint64_t id{}, id2{};
        bool submitted{};
        VkResult result{VK_SUCCESS};
        Clock::duration workerWait{};
    };
    struct Delivery {
        std::mutex mutex;
        std::condition_variable changed;
        // Replaced IDs outlive the three in-flight records. Keep them exact until a
        // successful lower wait proves that all earlier IDs have settled. If a client
        // supplies IDs but never waits, preserve real delivery when storage fills.
        std::array<uint64_t, 256> replaced{};
        size_t replacedCount{};
        uint64_t settledThrough{};
        [[nodiscard]] bool settledLocally(uint64_t id) const {
            return id <= settledThrough ||
                std::binary_search(replaced.begin(), replaced.begin() + replacedCount, id);
        }
        void confirmThrough(uint64_t id) {
            if (!replacedCount || id < replaced.front()) return;
            const auto end = replaced.begin() + replacedCount;
            const auto keep = std::upper_bound(replaced.begin(), end, id);
            settledThrough = *(keep - 1);
            replacedCount = static_cast<size_t>(std::move(keep, end, replaced.begin()) - replaced.begin());
        }
        // Registration order, oldest first.
        std::array<DeliveryRecord, slots> records{};
        size_t recordCount{};
        // Completion pacing (takeCompletionPacingWait, applicationAcquire) follows the
        // newest record only: the latest real.
        bool waitObserved{}, waitFinished{}, acquiredBeforeWait{}, delayTaken{};
        Clock::duration completionDelay{};
        Clock::time_point waitFinishedAt{};
        // Index of the record whose id or id2 is presentId, or recordCount when none.
        [[nodiscard]] size_t indexOf(uint64_t presentId) const {
            for (size_t i = 0; i < recordCount; ++i)
                if (records[i].id == presentId || records[i].id2 == presentId) return i;
            return recordCount;
        }
        // Marks the oldest unsubmitted record with these IDs as delivered by the worker.
        void submitLocked(uint64_t id, uint64_t id2, VkResult result, Clock::duration workerWait) {
            for (size_t i = 0; i < recordCount; ++i) {
                DeliveryRecord& record = records[i];
                if (record.submitted || record.id != id || record.id2 != id2) continue;
                record.submitted = true;
                record.result = result;
                record.workerWait = workerWait;
                return;
            }
        }
    };
    struct DeliveryKey {
        VkDevice device;
        VkSwapchainKHR swapchain;
        bool operator==(const DeliveryKey&) const = default;
    };
    struct DeliveryHash {
        size_t operator()(const DeliveryKey& key) const {
            return std::hash<VkDevice>{}(key.device) ^ (std::hash<VkSwapchainKHR>{}(key.swapchain) << 1);
        }
    };
    static std::unordered_map<DeliveryKey, std::shared_ptr<Delivery>, DeliveryHash>& deliveries() {
        static std::unordered_map<DeliveryKey, std::shared_ptr<Delivery>, DeliveryHash> values;
        return values;
    }
    static std::mutex& deliveriesMutex() {
        static std::mutex mutex;
        return mutex;
    }
    VkDevice device{};
    VkSwapchainKHR registeredSwapchain{};
    // GP1: the on-screen gate's owner and watcher (see setOnScreen). Null when the gate is inactive.
    OnScreenIds* onScreenIds{};
    OnScreenWatch* onScreenWatch{};
    std::shared_ptr<Delivery> delivery = std::make_shared<Delivery>();
    struct Metadata {
        VkFence fence{};
        uint64_t id{}, id2{};
        VkPresentModeKHR mode{};
        bool hasFence{}, hasId{}, hasId2{}, hasMode{};
        bool hasMetering{};
        uint32_t framesPerBatch{};
#if defined(VK_EXT_present_timing)
        // The application's VkPresentTimingInfoEXT, copied; the real present rebuilds
        // VkPresentTimingsInfoEXT around it.
        bool hasTiming{};
        VkPresentTimingInfoEXT timing{};
#endif
    };
    // A nonzero application ID registers a delivery record for waits on its real.
    static bool applicationIdentified(const Metadata& metadata) {
        return (metadata.hasId && metadata.id) || (metadata.hasId2 && metadata.id2);
    }
    [[nodiscard]] static std::optional<Metadata> snapshotChain(const void* chain) {
        Metadata copy;
        // Six known node kinds, each at most once. Bound even malformed input.
        for (unsigned n = 0; chain; ++n) {
            if (n == 6) return std::nullopt;
            VkStructureType type{};
            std::memcpy(&type, chain, sizeof(type));
            switch (type) {
#if defined(VK_NV_present_metering)
            case VK_STRUCTURE_TYPE_SET_PRESENT_CONFIG_NV: {
                VkSetPresentConfigNV node{};
                std::memcpy(&node, chain, sizeof(node));
                if (copy.hasMetering || !node.numFramesPerBatch || node.numFramesPerBatch > 8) return std::nullopt;
                copy.hasMetering = true; copy.framesPerBatch = node.numFramesPerBatch;
                break;
            }
#endif
            case VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT: {
                VkSwapchainPresentFenceInfoEXT node{};
                std::memcpy(&node, chain, sizeof(node));
                if (copy.hasFence || node.swapchainCount != 1 || !node.pFences) return std::nullopt;
                copy.hasFence = true; copy.fence = node.pFences[0];
                break;
            }
            case VK_STRUCTURE_TYPE_PRESENT_ID_KHR: {
                VkPresentIdKHR node{};
                std::memcpy(&node, chain, sizeof(node));
                if (copy.hasId || node.swapchainCount != 1 || !node.pPresentIds) return std::nullopt;
                copy.hasId = true; copy.id = node.pPresentIds[0];
                break;
            }
#if defined(VK_KHR_present_id2)
            case VK_STRUCTURE_TYPE_PRESENT_ID_2_KHR: {
                VkPresentId2KHR node{};
                std::memcpy(&node, chain, sizeof(node));
                if (copy.hasId2 || node.swapchainCount != 1 || !node.pPresentIds) return std::nullopt;
                copy.hasId2 = true; copy.id2 = node.pPresentIds[0];
                break;
            }
#endif
            case VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_EXT: {
                VkSwapchainPresentModeInfoEXT node{};
                std::memcpy(&node, chain, sizeof(node));
                if (copy.hasMode || node.swapchainCount != 1 || !node.pPresentModes) return std::nullopt;
                copy.hasMode = true; copy.mode = node.pPresentModes[0];
                break;
            }
#if defined(VK_EXT_present_timing)
            case VK_STRUCTURE_TYPE_PRESENT_TIMINGS_INFO_EXT: {
                // VKD3D-Proton's feedback and target-time request. Its one timing info is
                // copied by value, so the inner struct may not carry a pNext of its own.
                VkPresentTimingsInfoEXT node{};
                std::memcpy(&node, chain, sizeof(node));
                if (copy.hasTiming || node.swapchainCount != 1 || !node.pTimingInfos ||
                        node.pTimingInfos[0].pNext)
                    return std::nullopt;
                copy.hasTiming = true; copy.timing = node.pTimingInfos[0];
                break;
            }
#endif
            default: return std::nullopt;
            }
            const void* next{};
            std::memcpy(&next, static_cast<const std::byte*>(chain) +
                offsetof(VkBaseInStructure, pNext), sizeof(next));
            chain = next;
        }
        return copy;
    }
#if defined(VK_EXT_present_timing)
    // PT1 rule 1: a relative application target. An absolute or a zero target is forwarded as the application wrote it.
    [[nodiscard]] static bool relativeRequest(const VkPresentTimingInfoEXT& timing) noexcept {
        return timing.targetTime != 0 &&
            (timing.flags & VK_PRESENT_TIMING_INFO_PRESENT_AT_RELATIVE_TIME_BIT_EXT) != 0;
    }
    // PT1: floor(target * numerator / denominator) in integer ns, exact for any target. The numerator is at most the
    // denominator, so the product never overflows.
    [[nodiscard]] static uint64_t relativeShare(const uint64_t target, const uint64_t numerator,
            const uint64_t denominator) noexcept {
        return target / denominator * numerator + target % denominator * numerator / denominator;
    }
    // PT1, worker thread only: the relative target of the most recent real this worker presented with one, and the fields a
    // generated output of a later batch copies from it (rule 3). Forgotten by rules 4 and the 250 ms reset of run().
    struct RelativeTiming {
        bool valid{};
        VkSwapchainKHR swapchain{};
        VkPresentTimingInfoFlagsEXT flags{};
        uint64_t targetTime{};
        uint64_t timeDomainId{};
        VkPresentStageFlagsEXT stage{};
    };
    // PT2 rule 1: an absolute application target, a nonzero target without the relative flag.
    [[nodiscard]] static bool absoluteRequest(const VkPresentTimingInfoEXT& timing) noexcept {
        return timing.targetTime != 0 && (timing.flags & VK_PRESENT_TIMING_INFO_PRESENT_AT_RELATIVE_TIME_BIT_EXT) == 0;
    }
    // PT2 rule 3: the largest interval between two absolute targets that generated outputs share. A wider pair is not a
    // frame cadence (the application paused or changed its target), so it gives no share.
    static constexpr uint64_t absoluteIntervalLimitNs = 250'000'000;
    // PT2, worker thread only: the last two absolute reals this worker presented on one swapchain (rule 2), and the fields a
    // generated output of a later batch copies from the newer one (rule 3). A real switches which state is live (rule 4).
    struct AbsoluteTiming {
        bool valid{};
        bool haveOlder{};
        VkSwapchainKHR swapchain{};
        uint64_t olderTargetTime{};
        uint64_t newerTargetTime{};
        VkPresentTimingInfoFlagsEXT flags{};
        uint64_t timeDomainId{};
        VkPresentStageFlagsEXT stage{};
    };
    // PT2 rule 2: the newer target minus the older one, when both exist, the newer is later, and the pair is within the limit.
    [[nodiscard]] static bool absoluteInterval(const AbsoluteTiming& state, uint64_t& interval) noexcept {
        if (!state.valid || !state.haveOlder || state.newerTargetTime <= state.olderTargetTime) return false;
        interval = state.newerTargetTime - state.olderTargetTime;
        return interval <= absoluteIntervalLimitNs;
    }
    // PT2 rules 2 and 4: a presented absolute real joins the pair. Another timeDomainId (or another swapchain) starts a new
    // pair with this real alone, so no interval is ever taken across domains. The RELATIVE flag is never copied.
    static void recordAbsolute(AbsoluteTiming& state, const VkPresentTimingInfoEXT& timing,
            const VkSwapchainKHR swapchain) noexcept {
        if (!state.valid || state.swapchain != swapchain || state.timeDomainId != timing.timeDomainId) {
            state = AbsoluteTiming{};
            state.valid = true;
            state.swapchain = swapchain;
            state.timeDomainId = timing.timeDomainId;
        } else {
            state.olderTargetTime = state.newerTargetTime;
            state.haveOlder = true;
        }
        state.newerTargetTime = timing.targetTime;
        state.flags = static_cast<VkPresentTimingInfoFlagsEXT>(timing.flags &
            ~static_cast<VkPresentTimingInfoFlagsEXT>(VK_PRESENT_TIMING_INFO_PRESENT_AT_RELATIVE_TIME_BIT_EXT));
        state.stage = timing.targetTimeDomainPresentStage;
    }
#endif
    struct Job {
        VkSwapchainKHR swapchain{};
        uint32_t image{};
        VkSemaphore wait{};
        Metadata metadata{};
        Clock::time_point deadline{};
        bool generated{};
        Clock::time_point enqueued{};
        bool copyActive{};
        GeneratedCopy copy{};
        bool internalActive{};
        InternalRealCopy internal{};
        // Diagnostics only: the backend frame and interpolation position of a generated output.
        uint64_t backendFrame{};
        double phase{};
        bool directGenerated{};
        // RA1: the Reflex ID of the application present this output belongs to (0 for none).
        uint64_t reflexPresentId{};
    };
    // Shared admission for enqueue and enqueueInternalReal. The metadata snapshot,
    // present-ID registration and batch rules are the same for both.
    bool admit(const VkPresentInfoKHR& info, Clock::time_point deadline, bool generated,
            const InternalRealCopy* internal, OutputIdentity identity = {}, bool directGenerated = false,
            uint64_t reflexPresentId = 0, InlineCallOutcome* outcome = nullptr,
            const Readiness* implicitReadiness = nullptr) {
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
    struct Batch {
        std::array<Job, capacity> jobs{};
        size_t produced{}, consumed{}, limit{1};
        bool open{};
        Completion aggregate{};
        Readiness readiness{};
        // MB1: the unmoved deadline of the first output this batch dropped as a mailbox skip, or max. Worker thread only:
        // written and read only by run().
        Clock::time_point mailboxSlot{Clock::time_point::max()};
    };
    // The oldest pending batch is `head`; `count` pending batches follow it in
    // ring order. Only the newest pending batch can still be open.
    std::array<Batch, slots> batches{};
    size_t head{}, count{};
    // Finished batches not yet taken, oldest first. completionRoomLocked keeps
    // untaken completions plus pending batches within these entries, so every
    // retiring batch finds a free entry.
    std::array<std::optional<Completion>, 4> completedQueue{};
    std::shared_ptr<DeferredPresentQueue> queue;
    VkQueue outputQueue{};
    VkQueue lowerQueue() const noexcept { return outputQueue ? outputQueue : queue->queue; }
    PFN_vkQueuePresentKHR present;
    // RA1: the lower markers of this worker's presents, set once by setReflexMarkers.
    ReflexMarkerSink reflexMarkers;
    PFN_vkQueueSubmit queueSubmit{};
    FailureDrain failureDrain;
    // Worker only. No new lower acquires after an unreturned image or a broken chain.
    VkResult terminalError{VK_SUCCESS};
    mutable std::mutex mutex;
    std::condition_variable changed;
    bool stopping{};
    // TF1b/TF3: the behind flag (shared with the release gate, read without the lock). Written under mutex only.
    std::shared_ptr<FifoBehind> behind = std::make_shared<FifoBehind>();
    // TF1b, under mutex: a due generated output is in its lower-image poll. Set with behind, cleared when it finishes.
    bool lowerWaiting{};
    // XH2a: the worker's real polls that found no lower image by reason, and the longest worker real wait (us), since the last
    // take. Relaxed atomics: the worker adds to them under queue->mutex and takeWorkerRealPollCounts exchanges them without it.
    std::atomic<size_t> workerRealPollFence{}, workerRealPollAcquire{}, workerRealPollError{};
    std::atomic<size_t> workerRealWaitMaxUs{};
    // XH2a, worker thread only: when the last worker real wait over 50 ms was logged. At most one log line a second.
    Clock::time_point workerRealLogged{};
    // PT1: the relative targets forwarded since the last take, by output kind, and the last target of each in ns. Relaxed
    // atomics: the worker stores them, and takeTimingRelativeCounts reads the last targets without a lock.
    std::atomic<size_t> timingRelativeReal{}, timingRelativeGenerated{};
    std::atomic<uint64_t> timingRelativeRealLastNs{}, timingRelativeGeneratedLastNs{};
    // PT2: the absolute shares forwarded since the last take, the last share in ns, and the application's target kinds on the
    // worker reals that presented (relaxed atomics, like the PT1 counts).
    std::atomic<size_t> timingAbsoluteGenerated{}, timingAppRelative{}, timingAppAbsolute{}, timingAppZero{};
    std::atomic<uint64_t> timingAbsoluteGeneratedLeadNs{};
    // RP1: the lead and its config snapshot belong to the worker. The snapshot is unset until the first batch.
    RealPresentLead realPresentLead;
    std::optional<uint64_t> realLeadState;
    bool realLeadOn{};
    // L3, worker thread only: the phase of consecutive
    // batches that take the hold (BH2: just in time or not, with batch_hold on).
    BatchPhaseLock batchPhase;
    // BH2, worker thread only: whether the batch that last reached batchPhase was just in time.
    // A change between just in time and not starts the next batch from no phase.
    bool batchPhaseJustInTime{};
    uint64_t markerCursor{};

    // Refresh the lead setting at the start of each batch.
    void updateRealLead() noexcept {
        const auto state = realPresentLeadState();
        if (realLeadState && *realLeadState != state) {
            realPresentLead.reset();
            realPresentLeadNs.store(0, std::memory_order_relaxed);
        }
        realLeadState = state;
        const bool requested = !outputQueue && (state & 1) != 0;
        if (requested && !queue->readMarkerSamples) {
            static std::atomic<bool> reported{false};
            if (!reported.exchange(true, std::memory_order_relaxed))
                std::clog << "framegen-vulkan: real present lead unavailable reason=no-markers\n";
        }
        realLeadOn = requested && queue->readMarkerSamples;
        realPresentLeadOn.store(realLeadOn, std::memory_order_relaxed);
    }
    // RP1, caller holds queue->mutex, right after a worker present was marked: the lead's call record of that present.
    // The marker is read after it completes. Nothing is recorded with the lead off.
    void noteLeadCallLocked(const Readiness& ready, const bool generated, const Clock::time_point started,
            const Clock::time_point unmoved) noexcept {
        if (!realLeadOn) return;
        realPresentLead.call(ready.context, ready.source, generated,
            std::chrono::nanoseconds{steadyNanoseconds(started)},
            std::chrono::nanoseconds{steadyNanoseconds(unmoved)});
    }
    // Caller holds queue->mutex. Only markers from this swapchain feed its real present lead.
    void observeRealLeadLocked(const uint64_t context) noexcept {
        if (!realLeadOn) return;
        std::array<PresentMarkerSample, 16> samples;
        for (;;) {
            const auto count = queue->readMarkerSamplesLocked(&markerCursor, samples.data(), samples.size());
            for (size_t i = 0; i < count; ++i) {
                const auto& sample = samples[i];
                if (sample.context == context && realPresentLead.observe(sample))
                    realPresentLeadNs.store(realPresentLead.lead.count(), std::memory_order_relaxed);
            }
            if (count < samples.size()) return;
        }
    }
    std::thread worker;

    [[nodiscard]] size_t slotAt(size_t offset) const { return (head + offset) % slots; }
    [[nodiscard]] bool newestOpenLocked() const { return count && batches[slotAt(count - 1)].open; }
    // Every pending batch must be sealed and overlappable. Batches retained this
    // way are joined oldest first, keeping the newest two outputting.
    [[nodiscard]] bool retainableLocked() const {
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
    [[nodiscard]] size_t retainedBatchesLocked() const {
        return newestOpenLocked() ? size_t{1} : std::min(count, size_t{2});
    }
    // Each pending batch retires into the completion queue, and the batch being
    // admitted needs one entry too. Untaken completions occupy the other entries.
    [[nodiscard]] bool completionRoomLocked() const {
        const auto untaken = static_cast<size_t>(std::count_if(completedQueue.begin(), completedQueue.end(),
            [](const std::optional<Completion>& entry) { return entry.has_value(); }));
        return untaken + count + 1 <= completedQueue.size();
    }
    void openSlotLocked(size_t limit, Readiness ready, bool open) {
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
    void updateQueuedLocked() {
        const bool queued = count >= 2 && batches[slotAt(count - 1)].readiness.trueFifo &&
            batches[slotAt(count - 2)].consumed == 0;
        behind->set(!stopping && (queued || lowerWaiting));
    }
    void popCompletionLocked() {
        for (size_t i = 0; i + 1 < completedQueue.size(); ++i)
            completedQueue[i] = std::move(completedQueue[i + 1]);
        completedQueue.back().reset();
    }
    // Retires only the head: completions are reported in source order.
    void retireFinishedHeadsLocked() {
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
    // GP1: the application's own present ID of a real output (the ID the application waits on), or 0.
    static uint64_t applicationIdOf(const Metadata& metadata) {
        if (metadata.hasId && metadata.id) return metadata.id;
        if (metadata.hasId2 && metadata.id2) return metadata.id2;
        return 0;
    }
    // GP1: the lower ID of an application ID after its delivery wait (present-wait semantics, see
    // OnScreenIds::translate). A miss is logged once and retried in 1 ms steps, on the delivery
    // condition when there is one, until the ID is recorded or the budget ends. A zero budget polls
    // once. Returns false when the budget ended first.
    static bool resolveOnScreenId(OnScreenIds& ids, Delivery* const delivery, const uint64_t appId,
            const Clock::time_point started, const uint64_t budget, uint64_t& lowerId) {
        const bool bounded = budget != UINT64_MAX;
        const auto deadline = started + std::chrono::nanoseconds(std::min<uint64_t>(budget, INT64_MAX));
        for (;;) {
            if (const auto found = ids.translate(appId)) {
                lowerId = *found;
                return true;
            }
            if (ids.firstMiss())
                std::clog << "framegen-vulkan: gamescope on-screen profile: translation miss app_id="
                          << appId << '\n';
            if (bounded && Clock::now() >= deadline) return false;
            if (delivery) {
                std::unique_lock lock(delivery->mutex);
                delivery->changed.wait_for(lock, std::chrono::milliseconds{1});
            } else {
                std::this_thread::sleep_for(std::chrono::milliseconds{1});
            }
        }
    }
    // GP1, caller holds queue->mutex: a successful present with an on-screen lower ID records a
    // real's application ID for translation and pushes the ID to the watcher. Inactive: nothing.
    void noteOnScreenLocked(const Job& job, const Readiness& ready, const uint64_t lowerId,
            const VkResult result) noexcept {
        if (!onScreenIds || !lowerId || result < 0) return;
        if (!job.generated) onScreenIds->record(applicationIdOf(job.metadata), lowerId);
        onScreenWatch->push(lowerId, ready.context);
    }

    // One registry entry per live worker, shared by all of its identified batches.
    // Each identified batch appends a record. A full list drops its oldest submitted
    // record, and refuses the batch while every record is still unsubmitted. Waiters
    // retain shared state without acquiring the Swapchain owner or the queue lock.
    bool registerDeliveryLocked(const Metadata& metadata, VkSwapchainKHR swapchain) {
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

    // Callers hold queue->mutex and never sleep there. Every submit waits the
    // binary staged semaphore, the acquire too when it succeeded, and the preceding
    // copy of the same batch when set. A copy signals that image's present wait and
    // the continuation. A skip signals only the continuation. Every submit signals
    // the fence. The private queue's tail is signalled too (F9c, see submitPrivate).
    // D7b: lowerIndex is the lower image of a
    // copy and UINT32_MAX for a skip, which has no image. D7c: reason is the skip's SkipReason
    // (0 for a copy) and source the batch ordinal; both only label the submit's history record.
    static VkResult submitGeneratedWork(DeferredPresentQueue& queue, const GeneratedCopy& copy,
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

    // D6: runs one worker call made under queue->mutex and keeps the longest such
    // call in longestNs, so a poll loop reports its worst attempt. Clock reads happen
    // only when profile is set.
    template<typename Fn>
    static auto profiledLockCall(const bool profile, uint64_t& longestNs, Fn&& fn,
            Clock::time_point* const returnedAt = nullptr, Clock::time_point* const startedAt = nullptr) {
        if (!profile) return fn();
        const auto started = Clock::now();
        if (startedAt) *startedAt = started;
        const auto value = fn();
        const auto returned = Clock::now();
        if (returnedAt) *returnedAt = returned;
        longestNs = std::max(longestNs, nanosecondsOf(returned - started));
        return value;
    }
    static uint64_t nanosecondsOf(const Clock::duration duration) {
        return static_cast<uint64_t>(std::max<int64_t>(0,
            std::chrono::duration_cast<std::chrono::nanoseconds>(duration).count()));
    }

    // F9b: the outcome of one preparation attempt, kept by the worker until the deadline.
    struct InternalPreparation {
        // A lower image is acquired and its copy submitted: the deadline presents it.
        bool prepared{};
        bool acquired{};
        // An error ended the job before its wait: nothing waits and nothing presents.
        bool settled{};
        VkResult error{VK_SUCCESS};
        // Set when tryAcquire succeeded. A submit error reports it as the image index.
        uint32_t lowerIndex{};
        VkSemaphore presentWait{};
        uint64_t acquireNs{}, submitNs{};
        Clock::time_point copyAcquireReturned{}, copySubmitStarted{}, copySubmitReturned{};
        AcquireBounds copyAcquireBounds{};
    };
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
    InternalPreparation prepareInternalReal(const Job& job, const bool profile) {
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

    static VkResult acquireGenerated(const Job& job, const bool profile, uint32_t& index,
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
    InternalPreparation prepareGenerated(const Job& job, const Readiness& ready) {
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
    VkResult drainFailedLocked(const VkResult error, const std::span<const VkSemaphore> waits,
            const VkFence fence, const PFN_vkQueueSubmit fallback = nullptr) {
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

    void drainGeneratedLocked(const GeneratedCopy& copy, bool acquired, VkSemaphore& missing,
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
    void submitLowerLocked(const Job& job, const Readiness& ready, const VkPresentInfoKHR& info,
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
    void presentLower(const Job& job, const Readiness& ready, const void* chain,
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
    void presentInternalReal(Job& job, const Readiness& ready, const void* chain, Completion& result,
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

    bool canReplaceReal(const Metadata& metadata) const {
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
    bool newerBatchReady(VkSwapchainKHR swapchain) {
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

    struct ReadinessWait {
        VkResult result{VK_SUCCESS};
        Clock::time_point started{}, finished{};
        Clock::duration elapsed{};
        bool readyInExtension{};
    };

    static ReadinessWait waitForBatchReadiness(const Readiness& ready, const size_t limit) {
        ReadinessWait wait{.started = Clock::now()};
        const VkSemaphoreWaitInfo waitInfo{
            .sType = VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO,
            .semaphoreCount = 1, .pSemaphores = &ready.semaphore,
            .pValues = &ready.value,
        };
        // Backend signals have already been submitted. Keep the
        // producer free to start its next frame; timeout retains
        // ordinary semaphore-protected delivery of every image.
        const auto remaining = std::chrono::duration_cast<std::chrono::nanoseconds>(
            std::max(Clock::duration{}, ready.deadline - Clock::now())).count();
        wait.result = ready.wait(ready.device, &waitInfo,
            static_cast<uint64_t>(std::min(int64_t{50'000'000}, remaining)));
        wait.finished = Clock::now();
        wait.elapsed = wait.finished - wait.started;
        // F7 rule 3: a released batch waits once more on the same value,
        // bounded by its output budget and the 50 ms cap already spent.
        // Only a timeout qualifies; errors and the second timeout stay misses.
        if (wait.result == VK_TIMEOUT && ready.overlap &&
                ready.outputInterval > Clock::duration::zero()) {
            const auto extension = std::min(ready.outputInterval * static_cast<int64_t>(limit),
                std::chrono::milliseconds{50} - wait.elapsed);
            if (extension > Clock::duration::zero()) {
                const auto extensionStarted = Clock::now();
                wait.result = ready.wait(ready.device, &waitInfo, static_cast<uint64_t>(
                    std::chrono::duration_cast<std::chrono::nanoseconds>(extension).count()));
                wait.finished = Clock::now();
                wait.elapsed += wait.finished - extensionStarted;
                wait.readyInExtension = wait.result == VK_SUCCESS;
            }
        }
        return wait;
    }

    // The worker enters and leaves with the batch mutex unlocked.
    void waitForOutputDeadline(std::unique_lock<std::mutex>& lock, const Readiness& ready,
            const Clock::time_point deadline) {
        if (ready.latestOutput == Clock::time_point::max()) {
            std::this_thread::sleep_until(deadline);
            return;
        }
        lock.lock();
        changed.wait_until(lock, deadline, [this] { return stopping; });
        lock.unlock();
    }

#if defined(VK_EXT_present_timing)
    // PT4: these values are written to the output trace.
    enum class TimingKind : uint8_t {
        None = 0, Application = 1, RelativeReal = 2, RelativeGenerated = 3, AbsoluteGenerated = 4,
    };
    struct OutputTiming {
        VkPresentTimingInfoEXT info{};
        TimingKind kind{TimingKind::None};
        uint64_t absoluteLeadNs{};
    };

    // PT1 and PT2: split application targets across a batch using a local copy of the timing metadata.
    static OutputTiming timingForOutput(const Job& job, const Batch& batch, const RelativeTiming& relativeTiming,
            const AbsoluteTiming& absoluteTiming) {
        const auto& metadata = job.metadata;
        const size_t limit = batch.limit;
        const size_t index = batch.consumed;
        OutputTiming timing{
            .info = metadata.timing,
            .kind = metadata.hasTiming ? TimingKind::Application : TimingKind::None,
        };
        if (limit <= 1) return timing;
        if (job.generated && !metadata.hasTiming) {
            uint64_t interval{};
            if (relativeTiming.valid) {
                // Inherit one share of the remembered relative target, without reserving feedback.
                timing.info = VkPresentTimingInfoEXT{
                    .sType = VK_STRUCTURE_TYPE_PRESENT_TIMING_INFO_EXT,
                    .flags = relativeTiming.flags,
                    .targetTime = relativeTiming.targetTime / limit,
                    .timeDomainId = relativeTiming.timeDomainId,
                    .presentStageQueries = 0,
                    .targetTimeDomainPresentStage = relativeTiming.stage,
                };
                timing.kind = TimingKind::RelativeGenerated;
            } else if (absoluteInterval(absoluteTiming, interval)) {
                // Count every earlier generated output, including skips, to place this absolute share.
                size_t before{};
                for (size_t i = 0; i < index; ++i)
                    before += batch.aggregate.calls[i].generated ? 1 : 0;
                const uint64_t place = std::min<uint64_t>(before + 1, limit - 1);
                const uint64_t offset = relativeShare(interval, place, limit);
                timing.info = VkPresentTimingInfoEXT{
                    .sType = VK_STRUCTURE_TYPE_PRESENT_TIMING_INFO_EXT,
                    .flags = absoluteTiming.flags,
                    .targetTime = absoluteTiming.newerTargetTime + offset,
                    .timeDomainId = absoluteTiming.timeDomainId,
                    .presentStageQueries = 0,
                    .targetTimeDomainPresentStage = absoluteTiming.stage,
                };
                timing.kind = TimingKind::AbsoluteGenerated;
                timing.absoluteLeadNs = offset;
            }
        } else if (!job.generated && metadata.hasTiming && relativeRequest(metadata.timing)) {
            // The real takes the relative target less the shares of the generated outputs that presented.
            size_t presented{};
            for (size_t i = 0; i < index; ++i)
                presented += batch.aggregate.calls[i].generated && !batch.aggregate.calls[i].skipped ? 1 : 0;
            timing.info.targetTime = relativeShare(metadata.timing.targetTime,
                limit - std::min(presented, limit - 1), limit);
            timing.kind = TimingKind::RelativeReal;
        }
        return timing;
    }

    void recordOutputTimingLocked(const Job& job, const Completion& result, const OutputTiming& timing,
            RelativeTiming& relativeTiming, AbsoluteTiming& absoluteTiming) {
        if (job.generated) {
            if (result.skipped) return;
            if (timing.kind == TimingKind::RelativeGenerated) {
                timingRelativeGenerated.fetch_add(1, std::memory_order_relaxed);
                timingRelativeGeneratedLastNs.store(timing.info.targetTime, std::memory_order_relaxed);
            } else if (timing.kind == TimingKind::AbsoluteGenerated) {
                timingAbsoluteGenerated.fetch_add(1, std::memory_order_relaxed);
                timingAbsoluteGeneratedLeadNs.store(timing.absoluteLeadNs, std::memory_order_relaxed);
            }
            return;
        }

        if (timing.kind == TimingKind::RelativeReal && !result.skipped) {
            timingRelativeReal.fetch_add(1, std::memory_order_relaxed);
            timingRelativeRealLastNs.store(timing.info.targetTime, std::memory_order_relaxed);
        }
        const auto& metadata = job.metadata;
        // PT1 and PT2: a presented real remembers its own target. A skipped real with
        // a target of that kind keeps the corresponding history. Other reals clear it.
        const bool relative = metadata.hasTiming && relativeRequest(metadata.timing);
        const bool absolute = metadata.hasTiming && absoluteRequest(metadata.timing);
        if (!relative) {
            relativeTiming = {};
        } else if (!result.skipped) {
            relativeTiming = RelativeTiming{
                .valid = true, .swapchain = job.swapchain, .flags = metadata.timing.flags,
                .targetTime = metadata.timing.targetTime, .timeDomainId = metadata.timing.timeDomainId,
                .stage = metadata.timing.targetTimeDomainPresentStage,
            };
        }
        if (!absolute) {
            absoluteTiming = {};
        } else if (!result.skipped) {
            recordAbsolute(absoluteTiming, metadata.timing, job.swapchain);
        }
        if (metadata.hasTiming && !result.skipped) {
            if (metadata.timing.targetTime == 0) timingAppZero.fetch_add(1, std::memory_order_relaxed);
            else if (relative) timingAppRelative.fetch_add(1, std::memory_order_relaxed);
            else timingAppAbsolute.fetch_add(1, std::memory_order_relaxed);
        }
    }
#endif

    void run() {
        present_diagnostics::registerDeferredWorkerThread();
        std::unique_lock lock(mutex);
        Clock::duration readinessShift{};
        Clock::time_point readyAt{};
        Clock::duration slack{};
        // L3: a held batch's start minus readyAt (diagnostics only).
        Clock::duration batchPhaseHold{};
        // BH2: the first output's readiness block took the phase-locked hold.
        bool batchHeld{};
        // Readiness shift shared by the batch. An early hold-off batch can shorten its
        // generated intervals to spread the timing without shifting the real slot.
        Clock::duration batchShift{};
        Clock::duration slotCompression{};
        bool readinessMiss{};
        bool staleBatch{};
        VkSemaphore missingContinuation{};
        // A replaced real can be the only carrier of a persistent mode switch.
        // Keep it through further skips until this swapchain actually presents.
        VkSwapchainKHR pendingModeSwapchain{};
        VkPresentModeKHR pendingMode{};
        ReadinessWait readinessWait;
        Clock::duration workerWait{};
        // Last output of the previous batch on this worker, for cross-batch spacing.
        Clock::time_point previousStarted{}, previousFinished{}, previousScheduled{};
        bool havePrevious{};
        VkSwapchainKHR previousRealSwapchain{};
        int64_t priorRealSlot{}, priorRealMarker{};
        uint32_t heldLowerImages{};
        Clock::time_point lastBatchFinished{};
#if defined(VK_EXT_present_timing)
        // PT1 rule 4: the relative target a later batch's generated outputs share (worker thread only).
        RelativeTiming relativeTiming{};
        // PT2: the last two absolute reals, whose interval the next batch's generated outputs share (worker thread only).
        AbsoluteTiming absoluteTiming{};
#endif
        for (;;) {
            // TF1: the worker waits for a job, so nothing is behind schedule until the next job's lower image is due.
            // TF3: clear only when the wait below blocks. With a job pending the flag keeps the state that
            // updateQueuedLocked gave it, so a queued backlog still holds the game through the next output.
            if (!(count && batches[head].consumed < batches[head].produced)) behind->set(false);
            changed.wait(lock, [this] {
                return stopping || (count && batches[head].consumed < batches[head].produced);
            });
            if (stopping) {
                behind->set(false);
                return;
            }
            Batch& batch = batches[head];
            const size_t index = batch.consumed;
            const auto current = batch.jobs[index];
            const bool first = index == 0;
            if (first && (lastBatchFinished != Clock::time_point{} &&
                    Clock::now() - lastBatchFinished > std::chrono::milliseconds{250})) {
                batchPhase.reset();
                realPresentLead.forget();
#if defined(VK_EXT_present_timing)
                relativeTiming = {};
                absoluteTiming = {};
#endif
            }
#if defined(VK_EXT_present_timing)
            // PT1 rule 4: an output on another swapchain forgets the remembered target. PT2 rule 4 is the same for the pair.
            if (relativeTiming.valid && relativeTiming.swapchain != current.swapchain) relativeTiming = {};
            if (absoluteTiming.valid && absoluteTiming.swapchain != current.swapchain) absoluteTiming = {};
#endif
            const auto ready = batch.readiness;
            if (first) updateRealLead();
            if (first && ready.copyPhase == CopyPhase::Marker) {
                priorRealSlot = previousRealSwapchain == current.swapchain ? steadyNanoseconds(previousScheduled) : 0;
                priorRealMarker = 0;
            }
            const size_t limit = batch.limit;
            const bool copyTail = index > 0 &&
                (batch.jobs[index - 1].copyActive || batch.jobs[index - 1].directGenerated) &&
                !batch.aggregate.calls[index - 1].skipped;
            auto deadline = current.deadline;
            if (!first && slotCompression > Clock::duration::zero()) {
                deadline = std::max(current.deadline + batchShift +
                        slotCompression * static_cast<int64_t>(limit - 1 - index),
                    batch.aggregate.calls[index - 1].unmovedStart() + ready.outputInterval / 4);
            } else if (!first) {
                deadline = nextOutputDeadline(current.deadline + batchShift,
                    batch.jobs[index - 1].deadline + batchShift,
                    batch.aggregate.calls[index - 1].unmovedStart());
            }
            // A just-in-time batch does not chain from the previous batch's planned phase (see the readiness below).
            if (first && havePrevious && ready.overlap && !ready.justInTime &&
                    ready.outputInterval > Clock::duration::zero() &&
                    Clock::now() - previousFinished < ready.outputInterval)
                deadline = std::max(deadline, previousScheduled + ready.outputInterval -
                    ready.outputInterval / 16);
            // The previous output's start in unmoved time: its own correction is taken back.
            const auto unmovedGeneratedStart = copyTail
                ? batch.aggregate.calls[index - 1].unmovedStart()
                : Clock::time_point{};
            if (copyTail) {
                // The real after a generated output keeps its absolute slot (ES1: the previous output's unmoved
                // scheduled deadline plus the output interval, see copyTailFloor), but a release limit
                // may pull it in: no later than latestOutput, and at least a quarter output
                // interval after the generated present started. Generated outputs may start
                // up to a quarter output interval before the batch limit. FIFO still shows
                // each image at least one refresh.
                const auto previousUnmovedScheduled = batch.aggregate.calls[index - 1].scheduled -
                    batch.aggregate.calls[index - 1].offset;
                if (slotCompression == Clock::duration::zero())
                    deadline = std::max(deadline, copyTailFloor(previousUnmovedScheduled, unmovedGeneratedStart,
                        ready.outputInterval));
                const auto limitTail = [&](const Clock::time_point at) {
                    return ready.latestOutput == Clock::time_point::max() ? at
                        : std::min(at, std::max(ready.latestOutput, unmovedGeneratedStart + ready.outputInterval / 4));
                };
                deadline = limitTail(deadline);
            } else {
                deadline = std::min(deadline, ready.latestOutput);
            }
            // MB1: a real after a mailbox-skipped output takes the freed slot (the skipped output's unmoved slot), when earlier.
            if (!current.generated && batch.mailboxSlot != Clock::time_point::max())
                deadline = std::min(deadline, batch.mailboxSlot);
            const auto unmovedDeadline = deadline;
            // RP1: a real after a generated output of its batch presents earlier by the measured lead, but never before
            // the generated output's unmoved start plus a quarter interval. limitTail already keeps the unmoved deadline at
            // or after that floor, so the applied offset is zero or negative. It is kept with the call (see below). A real
            // without a lead is unchanged.
            // Only a successful metered G on this swapchain can release its own real immediately.
            // A skipped G, a fallback real or a caller's timing request keeps normal scheduling.
            const bool meteringNoWait = copyTail && index == 1 && limit == 2 && !current.generated &&
                current.internalActive && !realLeadOn && ready.copyPhase == CopyPhase::Off && !current.metadata.hasMetering &&
#if defined(VK_EXT_present_timing)
                !(current.metadata.hasTiming && current.metadata.timing.targetTime) &&
#endif
                batch.jobs[0].copy.metering == GeneratedCopy::Metering::DriverPaced &&
                batch.aggregate.calls[0].swapchain == current.swapchain &&
                batch.aggregate.calls[0].meteringFrames == 2 && batch.aggregate.calls[0].result >= VK_SUCCESS;
            const bool leadOutput = realLeadOn && copyTail && !current.generated;
            Clock::duration appliedLead{};
            if (meteringNoWait) {
                deadline = unmovedGeneratedStart;
            } else if (leadOutput) {
                deadline = std::max(unmovedDeadline - realPresentLead.lead,
                    unmovedGeneratedStart + ready.outputInterval / 4);
                appliedLead = deadline - unmovedDeadline;
            }
            lock.unlock();
            // A preparation holds at most one lower image for the current output.
            InternalPreparation prep{};
            // FI2: a real copied at its present call was prepared at admission. Its preparation is the call's outcome:
            // a lower image and wait to present, or a settled error. The worker never acquires or submits for it, and it
            // does not count toward heldLowerImages.
            if (current.internalActive && current.internal.prepared) {
                prep.settled = current.internal.preparedError < 0;
                prep.prepared = !prep.settled;
                prep.error = current.internal.preparedError;
                prep.lowerIndex = current.internal.preparedLower;
                prep.presentWait = current.internal.preparedWait;
            }
            const bool earlyGenerated = current.copyActive && current.copy.internalImages && ready.overlap;
            const auto prepare = [&] {
                // FI2: a call-prepared real already holds its preparation and never counts as a worker hold.
                if (current.internalActive && current.internal.prepared) return;
                {
                    const std::lock_guard stopLock(mutex);
                    if (stopping) return;
                }
                assert(heldLowerImages == 0);
                assert(heldLowerImages < workerHeldLowerImages);
                prep = current.internalActive ? prepareInternalReal(current, ready.profile)
                                               : prepareGenerated(current, ready);
                if (prep.prepared || prep.acquired) ++heldLowerImages;
                assert(heldLowerImages <= workerHeldLowerImages);
            };
            // The batch's unmoved deadline after its readiness (today's deadline with no correction).
            auto unmovedReady = unmovedDeadline;
            if (first) {
                workerWait = {};
                readinessShift = {};
                readyAt = {};
                slack = {};
                batchPhaseHold = {};
                batchHeld = false;
                // L3, BH2: a batch that takes no hold, or whose just-in-time mode differs from the previous batch's,
                // starts from no phase.
                if ((!ready.justInTime && !ready.batchHold) || ready.justInTime != batchPhaseJustInTime)
                    batchPhase.reset();
                batchPhaseJustInTime = ready.justInTime;
                batchShift = {};
                slotCompression = {};
                readinessMiss = false;
                staleBatch = false;
                missingContinuation = VK_NULL_HANDLE;
                readinessWait = {};
                if (ready.wait) {
                    readinessWait = waitForBatchReadiness(ready, limit);
                    workerWait += readinessWait.elapsed;
                    readinessMiss = readinessWait.result != VK_SUCCESS;
                    if (readinessMiss) {
                        batchPhase.reset();
                    } else {
                        readyAt = Clock::now();
                        if (current.reflexPresentId && reflexMarkers.attribution)
                            reflexMarkers.attribution->backlog.ready(current.reflexPresentId);
                        slack = unmovedReady - readyAt;
                        // L3: a just-in-time batch starts at its phase-locked time after its readiness
                        // (batch_phase.hpp). Only the quarter-interval guard after the previous real
                        // output's actual start can hold it later, and the lock then follows that start.
                        // BH2: a batch that is not just in time (only the cap-scheduled path, whose deadlines are the
                        // cap grid, since BH3) takes the same phase-locked start with batch_hold on, and no guard
                        // (the schedule spaces those). Its scheduled deadline below can hold it later.
                        // batchShift below carries readiness to the batch's later outputs.
                        auto start = readyAt;
                        if (ready.justInTime) {
                            if (ready.batchHold) {
                                start = batchPhase.start(readyAt, ready.outputInterval * static_cast<int64_t>(limit));
                            } else {
                                batchPhase.reset();
                            }
                            if (havePrevious) {
                                const auto guard = previousStarted + ready.outputInterval / 4;
                                if (guard > start) {
                                    start = guard;
                                    if (ready.batchHold) batchPhase.forceStart(start);
                                }
                            }
                        } else if (ready.batchHold) {
                            start = batchPhase.start(readyAt, ready.outputInterval * static_cast<int64_t>(limit));
                        }
                        batchHeld = ready.batchHold;
                        batchPhaseHold = start - readyAt;
                        readinessShift = std::max(Clock::duration{}, start - unmovedReady);
                        unmovedReady += readinessShift;
                        deadline = std::max(deadline, start);
                        // BH2: a held batch that is not just in time starts at the later of its schedule and the
                        // lock. When the schedule is later, the lock follows it, as the guard does. Never the unset maximum.
                        if (!ready.justInTime && ready.batchHold && deadline > start &&
                                deadline != Clock::time_point::max())
                            batchPhase.forceStart(deadline);
                    }
                }
                staleBatch = ready.mailbox && !readinessMiss && newerBatchReady(current.swapchain);
                batchShift = unmovedReady - current.deadline;
                if (ready.wait && !readinessMiss) {
                    if (ready.justInTime && !ready.batchHold && !staleBatch && current.generated &&
                            limit > 1 && previousRealSwapchain == current.swapchain &&
                            previousRealSwapchain != VK_NULL_HANDLE &&
                            unmovedReady + ready.outputInterval * static_cast<int64_t>(limit - 1) <= ready.latestOutput) {
                        // When G1 can run early, divide the window from the previous real's start
                        // to this batch's real slot evenly. The quarter-slot guard already applied
                        // to G1 bounds how much these intervals can shrink.
                        slotCompression = std::max(Clock::duration{},
                            (ready.outputInterval - (unmovedReady - previousStarted)) / static_cast<int64_t>(limit));
                        unmovedReady += slotCompression * static_cast<int64_t>(limit - 1);
                        deadline = std::max(deadline, unmovedReady);
                    }
                }
            }
            if (prep.acquired && current.copy.acquireProbe)
                current.copy.acquireProbe->sample(current.copy.device,
                    prep.copyAcquireReturned, prep.copyAcquireBounds);
            // Decide before even an early acquire. Only a private real can be released without
            // returning a lower image. A mixed batch that already presented a frame keeps its real.
            const bool mailboxSkip = mailboxDrop(ready.mailbox, staleBatch) && !prep.prepared && !prep.settled &&
                (current.generated ? current.copyActive :
                    current.internalActive && index > 0 &&
                    std::all_of(batch.aggregate.calls.begin(), batch.aggregate.calls.begin() + index,
                        [](const Call& call) { return call.skipReason == SkipReason::Mailbox; }) &&
                    canReplaceReal(current.metadata));
            if (mailboxSkip && current.generated)
                batch.mailboxSlot = std::min(batch.mailboxSlot, unmovedReady);
            const bool abortOutput = terminalError < 0 && !prep.prepared && !prep.settled;
            if (!abortOutput && !mailboxSkip && !ready.acquireAtDeadline && (current.internalActive || earlyGenerated) &&
                    !readinessMiss && !prep.prepared && !prep.settled)
                prepare();
            const auto scheduledDeadline = deadline;
            auto giveUpAt = Clock::time_point::max();
            // TF2 (waitForImage): no give-up window; a generated output waits for its lower image.
            if (!ready.waitForImage && current.copyActive && unmovedReady != Clock::time_point::max()) {
                giveUpAt = unmovedReady + current.copy.giveUp;
                // Generated outputs may start up to a quarter output interval before the
                // batch limit. FIFO still shows each image at least one refresh.
                if (ready.latestOutput != Clock::time_point::max())
                    giveUpAt = std::min(giveUpAt, ready.latestOutput - ready.outputInterval / 4);
            }
            // TF3: no clear before the deadline wait, so a queued backlog survives the head's first deadline. The
            // flag is updated when this output finishes. MB1: a mailbox-skipped output does not wait for its deadline.
            uint32_t copyPhaseNs{};
            bool timedCommit = false;
            if (!abortOutput && !readinessMiss && !prep.settled && !mailboxSkip && !meteringNoWait) {
                auto waitStarted = Clock::now();
                // Try one early acquire and copy. A busy image falls through to the
                // original deadline path. Never move an output or a batch anchor.
                if (ready.copyPhase != CopyPhase::Off && copyTail && current.internalActive && !prep.prepared &&
                        !current.metadata.hasMetering &&
                        !realLeadOn && !staleBatch && !ready.batchHold && ready.acquireAtDeadline &&
                        limit == 2 && index == 1 && batch.aggregate.calls[0].result >= 0 &&
#if defined(VK_EXT_present_timing)
                        !current.metadata.hasTiming &&
#endif
                        deadline != Clock::time_point::max() && waitStarted < deadline) {
                    const auto advance = ready.copyPhase == CopyPhase::Fixed ? fixedCopyAdvanceNs :
                        copyPhaseAdvanceNs(priorRealSlot, priorRealMarker,
                            steadyNanoseconds(batch.aggregate.calls[0].started), steadyNanoseconds(deadline));
                    if (advance) {
                        const auto early = deadline - std::chrono::nanoseconds{advance};
                        if (early > waitStarted) waitForOutputDeadline(lock, ready, early);
                        const auto woke = Clock::now();
                        if (woke < deadline) {
                            workerWait += woke - waitStarted;
                            copyPhaseNs = advance;
                            prepare();
                            waitStarted = Clock::now();
                        }
                    }
                }
                if (!prep.settled) {
                    auto wake = deadline;
                    if (outputQueue && ready.commitLeadUs && ready.copyPhase == CopyPhase::Off && !realLeadOn)
                        wake = dma::commitWake(deadline, waitStarted, ready.outputInterval, ready.commitLeadUs);
                    timedCommit = wake < deadline;
                    waitForOutputDeadline(lock, ready, wake);
                }
                workerWait += Clock::now() - waitStarted;
            }
            const auto& metadata = current.metadata;
            const void* chain{};
#if defined(VK_NV_present_metering)
            VkSetPresentConfigNV metering{
                .sType = VK_STRUCTURE_TYPE_SET_PRESENT_CONFIG_NV,
                .numFramesPerBatch = metadata.framesPerBatch,
            };
            if (metadata.hasMetering) chain = &metering;
#endif
            VkSwapchainPresentFenceInfoEXT fences{
                .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT,
                .swapchainCount = 1, .pFences = &metadata.fence,
            };
            if (metadata.hasFence) { fences.pNext = chain; chain = &fences; }
            // GP1: with the on-screen gate the application's ID nodes are not forwarded. One node
            // carries the lower ID instead; its value is written under queue->mutex at the present.
            uint64_t onScreenLowerId{};
            VkPresentIdKHR id{
                .sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR,
                .pNext = chain, .swapchainCount = 1, .pPresentIds = &metadata.id,
            };
            if (metadata.hasId && !onScreenIds) chain = &id;
#if defined(VK_KHR_present_id2)
            VkPresentId2KHR id2{
                .sType = VK_STRUCTURE_TYPE_PRESENT_ID_2_KHR,
                .pNext = chain, .swapchainCount = 1, .pPresentIds = &metadata.id2,
            };
            if (metadata.hasId2 && !onScreenIds) chain = &id2;
            VkPresentId2KHR onScreenNode{
                .sType = VK_STRUCTURE_TYPE_PRESENT_ID_2_KHR,
                .pNext = chain, .swapchainCount = 1, .pPresentIds = &onScreenLowerId,
            };
            if (onScreenIds) chain = &onScreenNode;
#endif
            VkSwapchainPresentModeInfoEXT mode{
                .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_EXT,
                .pNext = chain, .swapchainCount = 1,
                .pPresentModes = metadata.hasMode ? &metadata.mode : &pendingMode,
            };
            if (metadata.hasMode || pendingModeSwapchain == current.swapchain) chain = &mode;
#if defined(VK_EXT_present_timing)
            const auto timing = timingForOutput(current, batch, relativeTiming, absoluteTiming);
            VkPresentTimingsInfoEXT timings{
                .sType = VK_STRUCTURE_TYPE_PRESENT_TIMINGS_INFO_EXT,
                .pNext = chain, .swapchainCount = 1, .pTimingInfos = &timing.info,
            };
            if (timing.kind != TimingKind::None) chain = &timings;
#endif
#if defined(VK_NV_present_metering)
            // A remembered timing target takes precedence over either benchmark mode.
            const bool meterPair = current.copy.metering != GeneratedCopy::Metering::Off && first && limit == 2 &&
#if defined(VK_EXT_present_timing)
                timing.kind == TimingKind::None &&
#endif
                current.copyActive && current.generated && !metadata.hasMetering;
            if (meterPair) {
                metering.pNext = chain;
                metering.numFramesPerBatch = 2;
                chain = &metering;
            }
#endif
            auto job = current;
            Completion result;
            result.source = ready.source;
            result.enqueued = current.enqueued;
            result.readinessChecked = first && ready.wait;
            result.readinessStarted = readinessWait.started;
            result.readinessFinished = readinessWait.finished;
            result.readinessDeadline = ready.deadline;
            result.readinessResult = readinessWait.result;
            result.scheduled = scheduledDeadline;
            result.timedCommit = timedCommit;
            result.meteringNoWait = meteringNoWait;
            result.copyPhaseNs = copyPhaseNs;
            result.swapchain = job.swapchain;
            result.generated = job.generated;
            result.appPresentId = job.generated ? 0 : applicationIdOf(metadata);
            result.backendFrame = current.backendFrame;
            result.phase = current.phase;
            result.workerCopy = job.copyActive || job.directGenerated;
            result.callPrepared = job.internalActive && job.internal.prepared;
            result.generatedPrepared = job.directGenerated;
            result.outputQueue = lowerQueue();
            result.lateReadiness = first && readinessWait.readyInExtension;
            result.arrival = first ? ready.arrival : Clock::time_point{};
#if defined(VK_EXT_present_timing)
            // PT4: the timing this output forwards, copied for its output record. The three present paths below all use the chain
            // built above, so one copy covers them. Without a request the fields stay zero.
            if (timing.kind != TimingKind::None) {
                result.timingTarget = timing.info.targetTime;
                result.timingFlags = timing.info.flags;
                result.timingStage = timing.info.targetTimeDomainPresentStage;
                result.timingDomainId = timing.info.timeDomainId;
                result.timingKind = static_cast<uint8_t>(timing.kind);
            }
#endif
            // An unsubmitted signal must never become the next job's binary wait.
            // Every later staged semaphore has its own producer on the game queue.
            if (abortOutput && !job.internalActive) {
                result.skipped = true;
                result.skipReason = SkipReason::Error;
                result.result = terminalError;
                result.imageIndex = job.image;
                result.started = Clock::now();
                const std::lock_guard queueLock(queue->mutex);
                if (job.copyActive) {
                    drainGeneratedLocked(job.copy, false, missingContinuation, result);
                } else {
                    const auto waits = job.wait == missingContinuation ? std::span<const VkSemaphore>{}
                        : std::span<const VkSemaphore>{&job.wait, 1};
                    const auto drained = drainFailedLocked(terminalError, waits, metadata.fence);
                    if (drained != VK_SUCCESS) result.unsubmittedPresentFence = metadata.fence;
                    result.fenceHandled = true;
                }
                result.finished = Clock::now();
            } else if (job.internalActive && (mailboxSkip || abortOutput)) {
                // Consume a submitted continuation and release the private real without
                // a lower acquire, copy, present or deadline wait.
                result.workerCopy = true;
                result.skipped = true;
                result.imageIndex = UINT32_MAX;
                const std::lock_guard queueLock(queue->mutex);
                result.started = Clock::now();
                result.result = profiledLockCall(ready.profile, result.lockSubmitNs, [&] {
                    return job.internal.abandon(job.internal.owner.get(), queue->queue,
                        job.internal.applicationIndex, job.wait == missingContinuation ? VK_NULL_HANDLE : job.wait);
                });
                if (abortOutput && result.result == VK_SUCCESS) result.result = terminalError;
                result.finished = Clock::now();
                result.skipReason = result.result == VK_SUCCESS ? SkipReason::Mailbox : SkipReason::Error;
                batchPhase.reset();
            } else if (job.internalActive && prep.settled) {
                // F9b: the preparation ended the job. Nothing was waited or presented. FI2: a call-prepared
                // real's copy was made at its present call, so it is not a worker copy.
                result.workerCopy = !result.callPrepared;
                result.imageIndex = prep.lowerIndex;
                result.skipped = true;
                result.skipReason = SkipReason::Error;
                result.started = result.finished = Clock::now();
                result.result = prep.error;
                result.lockAcquireNs = prep.acquireNs;
                result.lockSubmitNs = prep.submitNs;
            } else if (job.internalActive && prep.prepared) {
                // The lower image was acquired and copied before the deadline: only the present remains. FI2: a
                // call-prepared real was copied at its present call, so it is not a worker copy.
                result.workerCopy = !result.callPrepared;
                result.internalPrepared = true;
                result.lockAcquireNs = prep.acquireNs;
                result.lockSubmitNs = prep.submitNs;
                result.copyAcquireReturned = prep.copyAcquireReturned;
                result.copySubmitStarted = prep.copySubmitStarted;
                result.copySubmitReturned = prep.copySubmitReturned;
                if (ready.trace) result.queueLockStarted = Clock::now();
                const std::lock_guard queueLock(queue->mutex);
                if (ready.trace) result.queueLockAcquired = Clock::now();
                bool drained = false;
                const VkResult rejected = job.internal.rejectPrepared
                    ? job.internal.rejectPrepared(job.internal.owner.get(), prep.presentWait, metadata.fence, drained)
                    : VK_SUCCESS;
                if (rejected == VK_SUCCESS) {
                    presentLower(job, ready, chain, prep.lowerIndex, prep.presentWait, result, &onScreenLowerId,
                        unmovedDeadline);
                } else {
                    result.fenceHandled = true;
                    if (!drained) result.unsubmittedPresentFence = metadata.fence;
                    result.imageIndex = prep.lowerIndex;
                    result.skipped = true;
                    result.skipReason = SkipReason::Error;
                    result.started = result.finished = Clock::now();
                    result.result = rejected;
                }
            } else if (job.internalActive) {
                presentInternalReal(job, ready, chain, result, &onScreenLowerId, unmovedDeadline);
            } else {
                VkResult skipResult = earlyGenerated && prep.settled ? prep.error : VK_SUCCESS;
                bool acquired = earlyGenerated && prep.acquired;
                bool copyPending{};
                const bool generatedPrepared = earlyGenerated && prep.prepared;
                if (earlyGenerated) {
                    result.lockAcquireNs = prep.acquireNs;
                    result.lockSubmitNs = prep.submitNs;
                }
                if (generatedPrepared) {
                    job.image = prep.lowerIndex;
                    job.wait = prep.presentWait;
                    result.generatedPrepared = true;
                    result.copyAcquireReturned = prep.copyAcquireReturned;
                    result.copySubmitStarted = prep.copySubmitStarted;
                    result.copySubmitReturned = prep.copySubmitReturned;
                    result.copyAcquireBounds = prep.copyAcquireBounds;
                }
                // Readiness, stopping and mailbox replacement can skip unprepared outputs.
                // With waitForImage, polling continues until an image is available, an error occurs,
                // or the worker stops.
                SkipReason skipWhy = SkipReason::None;
                if (job.copyActive && !generatedPrepared && !prep.settled) {
                    uint32_t image{};
                    VkResult acquireResult = VK_NOT_READY;
                    lock.lock();
                    if (readinessMiss) skipWhy = SkipReason::Readiness;
                    else if (stopping) skipWhy = SkipReason::Stopping;
                    else if (mailboxSkip) skipWhy = SkipReason::Mailbox;
                    lock.unlock();
                    // At least one attempt is made unless readiness, stopping or a mailbox drop (MB1) already skipped.
                    while (skipWhy == SkipReason::None) {
                        {
                            const std::lock_guard queueLock(queue->mutex);
                            // D7d: timed and noted only with history; not-ready and timed-out polls are not noted.
                            const bool noted = queue->history;
                            const auto acquireStarted = noted ? Clock::now() : Clock::time_point{};
                            queue->beginCall(lowerOpAcquireGenerated, UINT32_MAX);
                            acquireResult = acquireGenerated(job, ready.profile, image,
                                result.lockAcquireNs, result.copyAcquireReturned, result.copyAcquireBounds);
                            queue->endCall();
                            if (noted && acquireResult != VK_NOT_READY && acquireResult != VK_TIMEOUT) {
                                const bool gotImage = acquireResult == VK_SUCCESS || acquireResult == VK_SUBOPTIMAL_KHR;
                                queue->noteLower(lowerOpAcquireGenerated, job.swapchain,
                                    gotImage ? image : UINT32_MAX, acquireResult, ready.source,
                                    steadyNanoseconds(acquireStarted), steadyNanoseconds(Clock::now()));
                            }
                        }
                        // TF1 (trueFifo, FIFO only): a due generated output without a free lower image keeps the worker
                        // behind schedule. TF2 (waitForImage) makes it wait in every present mode. TF3: the flag is
                        // written under mutex, like updateQueuedLocked, so the two writes cannot interleave.
                        if (ready.trueFifo && (acquireResult == VK_NOT_READY || acquireResult == VK_TIMEOUT)) {
                            lock.lock();
                            lowerWaiting = true;
                            behind->set(true);
                            lock.unlock();
                        }
                        if (acquireResult < 0 || acquireResult == VK_SUCCESS ||
                                acquireResult == VK_SUBOPTIMAL_KHR)
                            break;
                        if (Clock::now() >= giveUpAt) {
                            // No lower image by the end of the window: the output is skipped.
                            skipWhy = SkipReason::Acquire;
                            break;
                        }
                        lock.lock();
                        const bool stopped = stopping;
                        lock.unlock();
                        if (stopped) { skipWhy = SkipReason::Stopping; break; }
                        std::this_thread::sleep_for(std::chrono::microseconds{250});
                    }
                    acquired = acquireResult == VK_SUCCESS || acquireResult == VK_SUBOPTIMAL_KHR;
                    if (acquireResult < 0) {
                        skipResult = acquireResult;
                    } else if (acquired && image < job.copy.imageCount) {
                        job.image = image;
                        job.wait = job.copy.presentWaits.at(image);
                        copyPending = true;
                    } else if (acquired) {
                        // The image cannot be returned, so it is reported as an error.
                        skipResult = VK_ERROR_UNKNOWN;
                    }
                }
                result.imageIndex = job.image;
                result.presentWait = job.wait;
                const VkPresentInfoKHR info{
                    .sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
                    .pNext = chain,
                    .waitSemaphoreCount = 1, .pWaitSemaphores = &job.wait,
                    .swapchainCount = 1, .pSwapchains = &job.swapchain,
                    .pImageIndices = &job.image,
                };
                {
                    if (ready.trace) result.queueLockStarted = Clock::now();
                    const std::lock_guard queueLock(queue->mutex);
                    if (ready.trace) result.queueLockAcquired = Clock::now();
                    bool presentOutput = !job.copyActive || generatedPrepared;
                    if (job.copyActive && !generatedPrepared) {
                        if (copyPending) {
                            const VkResult copied = profiledLockCall(ready.profile, result.lockSubmitNs, [&] {
                                return submitGeneratedWork(*queue, job.copy, true,
                                    job.copy.copies.at(job.image), job.wait, job.image,
                                    0, ready.source);
                            }, &result.copySubmitReturned, &result.copySubmitStarted);
                            presentOutput = copied == VK_SUCCESS;
                            if (copied < 0) skipResult = copied;
                        }
                        if (!presentOutput) {
                            // D7c: the same rule as result.skipReason below, computed before the signal.
                            const auto signalReason = static_cast<uint8_t>(
                                skipResult < 0 || skipWhy == SkipReason::None ? SkipReason::Error : skipWhy);
                            const VkResult signalled = profiledLockCall(ready.profile, result.lockSubmitNs, [&] {
                                return retryAllocationFailure([&] {
                                    return submitGeneratedWork(*queue, job.copy,
                                        acquired, VK_NULL_HANDLE, VK_NULL_HANDLE, UINT32_MAX,
                                        signalReason, ready.source);
                                });
                            });
                            if (signalled < 0) {
                                terminalError = signalled;
                                if (allocationFailure(signalled)) {
                                    drainGeneratedLocked(job.copy, acquired, missingContinuation, result);
                                } else {
                                    missingContinuation = job.copy.continuation;
                                    result.unsubmittedRenderFence = job.copy.fence;
                                }
                            }
                            if (skipResult == VK_SUCCESS) skipResult = signalled;
                        }
                    }
                    if (presentOutput) {
                        if (job.copy.acquireProbe)
                            job.copy.acquireProbe->sample(job.copy.device,
                                result.copyAcquireReturned, result.copyAcquireBounds);
                        result.started = Clock::now();
                        // GP1: the lower ID of this present, handed out under queue->mutex.
                        if (onScreenIds) onScreenLowerId = onScreenIds->allocate();
                        queue->beginCall(lowerOpPresentGenerated, job.image);
                        result.presentId = present_diagnostics::lowerPresentId(chain);
                        submitLowerLocked(job, ready, info, result);
                        queue->endCall();
                        result.finished = Clock::now();
#if defined(VK_NV_present_metering)
                        if (meterPair && !result.skipped) {
                            result.meteringFrames = 2;
                            result.meteringFeedback = metering.presentConfigFeedback;
                        }
#endif
                        if (job.copy.acquireProbe)
                            job.copy.acquireProbe->sample(job.copy.device,
                                result.copyAcquireReturned, result.copyAcquireBounds);
                        priorRealMarker = outputQueue ? 0 : queue->markPresentLocked(
                            ready.context, ready.source, result.feedback, job.generated);
                        noteLeadCallLocked(ready, job.generated, result.started, unmovedDeadline);
                        observeRealLeadLocked(ready.context);
                        if (onScreenIds)
                            noteOnScreenLocked(job, ready, onScreenLowerId, result.result);
                        // D7d: the generated lower present, noted only with history.
                        if (queue->history)
                            queue->noteLower(lowerOpPresentGenerated, job.swapchain, job.image, result.result,
                                ready.source, steadyNanoseconds(result.started), steadyNanoseconds(result.finished));
                        if (ready.profile) result.lockPresentNs = nanosecondsOf(result.finished - result.started);
                        if (ready.copyStatus && ready.copyFence) {
                            result.copyChecked = true;
                            result.copyStatus = ready.copyStatus(ready.device, ready.copyFence);
                            result.copySampledAt = Clock::now();
                        }
                    } else {
                        result.skipped = true;
                        // An acquire, copy or signal error outranks the skip decision.
                        result.skipReason = skipResult < 0 || skipWhy == SkipReason::None
                            ? SkipReason::Error : skipWhy;
                        result.started = Clock::now();
                        result.finished = result.started;
                        result.result = skipResult;
                    }
                }
            }
            if (result.skipReason == SkipReason::Mailbox && !job.generated && metadata.hasMode) {
                pendingModeSwapchain = job.swapchain;
                pendingMode = metadata.mode;
            } else if (!result.skipped && pendingModeSwapchain == job.swapchain) {
                pendingModeSwapchain = VK_NULL_HANDLE;
            }
            // RP1: a real that presented with its lead keeps the lead as its offset, so unmovedStart() stays the unmoved start.
            if (leadOutput && !result.skipped) result.offset = appliedLead;
            // A prepared output still presents during stop/retirement unless the lower
            // swapchain has already failed and the copy wait was drained locally.
            heldLowerImages = 0;
            // A skipped job signals its fence once after its own copy, abandon or skip.
            // A lower present that enqueued work never gets a second signal.
            // A rejected copy or failed lower present owns its fence and binary wait together.
            if (result.skipped && !result.fenceHandled && metadata.hasFence && metadata.fence) {
                assert(queueSubmit != nullptr);
                const std::lock_guard queueLock(queue->mutex);
                const auto signalled = submitPresentRelease(metadata.fence, [&] {
                    return signalUnforwardedPresentFence(queueSubmit, queue->queue, metadata.fence);
                });
                if (signalled < 0) result.unsubmittedPresentFence = metadata.fence;
                if (signalled < 0 && result.result == VK_SUCCESS) {
                    result.result = signalled;
                    result.skipReason = SkipReason::Error;
                }
            }
            if (applicationIdentified(metadata)) {
                {
                    // Batches are presented in order, so this is the oldest unsubmitted record with these IDs.
                    const std::lock_guard deliveryLock(delivery->mutex);
                    if (result.skipReason == SkipReason::Mailbox)
                        delivery->replaced[delivery->replacedCount++] = applicationIdOf(metadata);
                    delivery->submitLocked(metadata.hasId ? metadata.id : 0,
                        metadata.hasId2 ? metadata.id2 : 0, result.result, workerWait);
                }
                delivery->changed.notify_all();
            }
            lock.lock();
            batch.aggregate.source = ready.source;
            batch.aggregate.outputInterval = ready.outputInterval;
            batch.aggregate.justInTime = ready.justInTime;
            batch.aggregate.held = batchHeld;
            batch.aggregate.batchPhaseHold = batchPhaseHold;
            batch.aggregate.readinessShift = readinessShift;
            batch.aggregate.readyAt = readyAt;
            batch.aggregate.slack = slack;
            batch.aggregate.readinessMiss = readinessMiss;
            if (readinessWait.result < 0) batch.aggregate.result = readinessWait.result;
            if (batch.aggregate.count == 0) batch.aggregate.started = result.started;
            batch.aggregate.finished = result.finished;
            if (batch.aggregate.result >= 0 && (result.result < 0 || batch.aggregate.result == VK_SUCCESS))
                batch.aggregate.result = result.result;
            batch.aggregate.calls[batch.aggregate.count++] = result;
            ++batch.consumed;
            // TF1b ends with its output. TF3 counts this output as presented for the batch before the newest.
            lowerWaiting = false;
            updateQueuedLocked();
            if (batch.consumed == batch.produced) lastBatchFinished = Clock::now();
            // The worker is done with an internal real job; drop its owner reference.
            batch.jobs[index].internal = {};
#if defined(VK_EXT_present_timing)
            recordOutputTimingLocked(current, result, timing, relativeTiming, absoluteTiming);
#endif
            if (!result.skipped) {
                previousStarted = result.startedUnsnapped();
                previousFinished = result.finished;
                // Use the earlier of the scheduled slot and the actual start as the next batch anchor.
                // Take back any real present lead to keep the next batch on the planned cadence.
                // Driver pacing removes only the intra-pair wait. Keep the next batch's nominal anchor.
                previousScheduled = meteringNoWait ? unmovedDeadline :
                    std::min(result.scheduled, result.startedUnsnapped()) - result.offset;
                havePrevious = true;
            }
            previousRealSwapchain = !current.generated && !result.skipped && result.result >= VK_SUCCESS
                ? current.swapchain : VK_NULL_HANDLE;
            retireFinishedHeadsLocked();
            changed.notify_all();
        }
    }
};
}

/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include "generated_frame_plan.hpp"
#include "swapchain/batch_phase.hpp"
#include "swapchain/copy_phase.hpp"
#include "swapchain/commit_timing.hpp"
#include "swapchain/deferred_present_queue.hpp"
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
    bool beginBatch(size_t limit, Readiness readiness);
    bool beginBatch(size_t limit) { return beginBatch(limit, Readiness{}); }
    void closeBatch();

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
            uint64_t reflexPresentId = 0);

    // Timeout follows acquire semantics. A poll never blocks. Completed errors
    // remain the swapchain owner's responsibility, rather than being discarded
    // by another surface or a device-idle request.
    // retainNewest waits only for the batches older than the ones it keeps (see
    // retainedBatchesLocked). Kept batches remain outputting, so their join is
    // left to a later call.
    std::optional<Completion> finish(uint64_t timeoutNs, bool retainNewest = false);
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
    bool admit(const VkPresentInfoKHR& info, Clock::time_point deadline, bool generated,
            const InternalRealCopy* internal, OutputIdentity identity = {}, bool directGenerated = false,
            uint64_t reflexPresentId = 0, InlineCallOutcome* outcome = nullptr,
            const Readiness* implicitReadiness = nullptr);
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
    [[nodiscard]] bool retainableLocked() const;
    [[nodiscard]] size_t retainedBatchesLocked() const;
    [[nodiscard]] bool completionRoomLocked() const;
    void openSlotLocked(size_t limit, Readiness ready, bool open);
    void updateQueuedLocked();
    void popCompletionLocked();
    void retireFinishedHeadsLocked();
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

    bool registerDeliveryLocked(const Metadata& metadata, VkSwapchainKHR swapchain);

    static VkResult submitGeneratedWork(DeferredPresentQueue& queue, const GeneratedCopy& copy,
            const bool acquired, const VkCommandBuffer command, const VkSemaphore presentWait,
            const uint32_t lowerIndex, const uint8_t reason, const uint64_t source);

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
    InternalPreparation prepareInternalReal(const Job& job, const bool profile);

    static VkResult acquireGenerated(const Job& job, const bool profile, uint32_t& index,
            uint64_t& longestNs, Clock::time_point& returnedAt, AcquireBounds& bounds);

    InternalPreparation prepareGenerated(const Job& job, const Readiness& ready);

    VkResult drainFailedLocked(const VkResult error, const std::span<const VkSemaphore> waits,
            const VkFence fence, const PFN_vkQueueSubmit fallback = nullptr);

    void drainGeneratedLocked(const GeneratedCopy& copy, bool acquired, VkSemaphore& missing,
            Completion& result);

    void submitLowerLocked(const Job& job, const Readiness& ready, const VkPresentInfoKHR& info,
            Completion& result);

    void presentLower(const Job& job, const Readiness& ready, const void* chain,
            const uint32_t lowerIndex, const VkSemaphore presentWait, Completion& result,
            uint64_t* const onScreenId, const Clock::time_point unmoved);

    void presentInternalReal(Job& job, const Readiness& ready, const void* chain, Completion& result,
            uint64_t* const onScreenId, const Clock::time_point unmoved);

    bool canReplaceReal(const Metadata& metadata) const;

    bool newerBatchReady(VkSwapchainKHR swapchain);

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

    struct Worker;
    void run();
};
}

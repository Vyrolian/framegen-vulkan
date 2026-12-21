/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once
#include "swapchain/internal_images.hpp"
#include "swapchain/dmabuf_policy.hpp"
#include "swapchain/deferred_present.hpp"
#include "swapchain/inline_generation.hpp"
#include "swapchain/retirement.hpp"
#include "present_diagnostics.hpp"
#include "fgvk-common/helpers/errors.hpp"
#include "fgvk-common/vulkan/command_buffer.hpp"
#include "fgvk-common/vulkan/gpu_clock.hpp"
#include "fgvk-common/vulkan/timestamp_query_pool.hpp"
#include "fgvk-common/vulkan/semaphore.hpp"
#include "fgvk-common/vulkan/timeline_semaphore.hpp"
#include "fgvk-common/vulkan/vulkan.hpp"
#include <algorithm>
#include <array>
#include <atomic>
#include <bitset>
#include <cstdio>
#include <cstdlib>
#include <exception>
#include <iostream>
#include <mutex>
#include <optional>
#include <sstream>
#include <string>
#include <system_error>
#include <thread>
#include <utility>
#include <vector>
#include <vulkan/vulkan_core.h>

namespace fgvk::layer {

    struct InternalSwapchainImages::Impl {
        static constexpr size_t stallProbeIndexSlots = 8;
        VkDevice device{VK_NULL_HANDLE};
        vk::VulkanDeviceFuncs funcs{};
        std::shared_ptr<DeferredPresentQueue> queue;
        VkSwapchainKHR lowerSwapchain{VK_NULL_HANDLE};
        VkExtent2D extent{};
        InternalImageRing ring;

        std::vector<VkImage> images;
        std::vector<VkDeviceMemory> memories;
        std::vector<VkImage> lowerImages;
        // Copy of the application's view formats, read by createImages. Owned here: the
        // caller's create chain is not kept.
        std::vector<VkFormat> viewFormats;

        // One release timeline per queue. `release` is signalled only on the private queue, `callRelease`
        // only on the game queue at the present call. Each has one signalling queue, so no cross-queue wait is needed.
        std::optional<vk::TimelineSemaphore> release;
        std::optional<vk::TimelineSemaphore> callRelease;
        // Serialised by queue->mutex: the last value of each timeline and everything the copy and
        // release paths write. The emulated acquire never touches these. It reads only
        // the ring (its own mutex) and the release and tail counters, and it takes
        // queue->mutex only for the queued submit (F10).
        // Private values: queue->mutex only. lastCallReleaseValue is written by the game-queue submit and read by the
        // worker, so it is guarded by the leaf mutex below.
        uint64_t lastReleaseValue{0};
        uint64_t lastCallReleaseValue{0};
        bool computeOutput{};
        VkCommandPool computeCopyPool{};
        // Only used on the extra compute queue. Reuse is ordered across submits
        // by the transfer barrier before the next write.
        VkBuffer scratch{};
        VkDeviceMemory scratchMemory{};
        VkCommandPool genPool{};
        // Only the private compute queue uses scratch. The first transfer
        // barrier orders reuse after either kind of output.
        void viaBuffer(VkCommandBuffer cmd, VkImage source, VkImage target) const;
        bool allocateScratch(const vk::Vulkan& vk, VkFormat format);
        std::optional<vk::TimelineSemaphore> computeRelease;
        uint64_t lastComputeReleaseValue{};
        std::vector<std::optional<vk::CommandBuffer>> computeCopies;
        uint64_t lastRejectedComputeReleaseValue{};
        // Release value of the last rejected output. The retirement path waits for it.
        uint64_t lastRejectedRealReleaseValue{0};
        uint64_t lastRejectedCallReleaseValue{0};
        uint64_t lastRejectedTailValue{0};
        // The leaf mutex protects the game queue's release value and copy timestamp state.
        // It is taken alone or inside queue->mutex, and never held across a submit or blocking wait.
        std::mutex leaf;
        // The family of the command pool the copies are recorded from (vk.cmdpool(), created for the application's
        // queue family). A call-side copy needs the game queue to be of this family (rule 5). Set in initialize().
        uint32_t copyFamily{UINT32_MAX};
        std::vector<vk::Semaphore> copied;
        // One binary semaphore per application image. releaseNotHandedOff signals it on
        // the application queue and the private release waits it, so the private release
        // timeline is only ever signalled on the private queue.
        std::vector<vk::Semaphore> handoff;
        std::vector<vk::Semaphore> lowerAcquire;
        std::vector<VkFence> lowerFences;
        uint32_t lowerHead{0};
        // Lower-acquire slot committed by the last worker acquire. Only the
        // worker sets it, under queue->mutex, and submit reads it under the same lock.
        uint32_t workerSlot{0};
        // Index applicationIndex * lowerImages.size() + lowerIndex. Recorded on
        // the game thread by ensureCopies and only read afterwards.
        std::vector<std::optional<vk::CommandBuffer>> copies;
        // T3b, diagnostics only: one timestamp pair per copy pair (same index as copies).
        // The pool pointer and context are set on the game thread under queue->mutex;
        // timed is written when a pair is recorded (game thread), pending/pendingSource
        // under queue->mutex. copySource is written lock-free by the game thread.
        std::unique_ptr<vk::TimestampQueryPool> copyTimes;
        std::optional<vk::CalibratedClock> copyClock;
        present_diagnostics::Clock::time_point copyClockAt{};
        uint64_t copyContext{};
        std::vector<char> copyTimed, copyPending;
        std::vector<ReleaseTimeline> copyPendingTimeline;
        // FI2b rule 6: the release value a pending copy signals on its timeline (copyPendingTimeline picks it). Its
        // timestamps are read only once that value is reached.
        std::vector<uint64_t> copyPendingValue;
        std::vector<uint64_t> copyPendingSource;
        std::unique_ptr<std::atomic<uint64_t>[]> copySource;
        bool copyTimesTried{};

        // The semaphore of each image's latest acquire when it was signalled on the host, else null.
        std::array<std::atomic<VkSemaphore>, InternalImageRing::maxCount> hostAcquires{};
        std::atomic<VkResult> sticky{VK_SUCCESS};
        std::atomic<bool> lowerSuboptimal{false};
        // D7, pacing profile only: the release wait value, application index and tail wait
        // value of the latest emulated acquire submit. Stored before that submit.
        std::atomic<uint64_t> probeAcquireWait{0};
        std::atomic<uint64_t> probeAcquireIndex{0};
        std::atomic<uint64_t> probeAcquireTail{0};
        // D7d, pacing profile only: the release wait value and tail value of the latest emulated
        // acquire of each application index below stallProbeIndexSlots, and the steady-clock time
        // (ns, zero when never stored) of that store. Stored with the probeAcquire* values.
        std::array<std::atomic<uint64_t>, stallProbeIndexSlots> probeWaitOf{}, probeTailOf{};
        std::array<std::atomic<int64_t>, stallProbeIndexSlots> probeAtOf{};

        Impl(const vk::Vulkan& vk, const VkSwapchainKHR lower, const uint32_t imageCount,
                std::shared_ptr<DeferredPresentQueue> presentQueue)
            : device(vk.dev()), funcs(vk.df()),
              queue(std::move(presentQueue)), lowerSwapchain(lower),
              ring(imageCount) {}

        ~Impl();

        bool initialize(const vk::Vulkan& vk, const VkSwapchainCreateInfoKHR& application,
                VkExtent2D applicationExtent, std::span<const VkImage> lowerHandles,
                uint32_t imageCount);
        bool createImages(const vk::Vulkan& vk, const VkSwapchainCreateInfoKHR& application,
                uint32_t imageCount);
        VkCommandBuffer copyCommandFor(const vk::Vulkan& vk, uint32_t applicationIndex,
                uint32_t lowerIndex, bool compute = false);
        // Caller holds queue->mutex. Submits one release-timeline signal on
        // submitQueue, after waits, and frees applicationIndex at that value. Callers
        // pass the private queue, which also signals the F9c tail. On failure the image
        // is freed at the last submitted value of that timeline and the error is sticky.
        VkResult releaseLocked(VkQueue submitQueue, uint32_t applicationIndex,
            std::span<const VkSemaphore> waits, VkFence fence = VK_NULL_HANDLE);
        // The timeline semaphore of a value on the given timeline.
        [[nodiscard]] VkSemaphore timelineHandle(const ReleaseTimeline timeline) const {
            return timelineHandleOf(std::array{release->handle(), callRelease->handle(),
                computeRelease ? computeRelease->handle() : VK_NULL_HANDLE}, timeline);
        }
        // FI2b, caller holds queue->mutex: the last value submitted on a timeline.
        [[nodiscard]] uint64_t& lastValueOf(const ReleaseTimeline timeline) noexcept {
            if (timeline == ReleaseTimeline::Compute) return lastComputeReleaseValue;
            return timeline == ReleaseTimeline::Private ? lastReleaseValue : lastCallReleaseValue;
        }
        // FI2b, caller holds queue->mutex: the release signal of a submit on submitQueue. The private queue
        // signals `release`, any other queue (the game queue at the call) signals `callRelease`.
        [[nodiscard]] ReleaseSignal releaseSignalOn(const VkQueue submitQueue) {
            if (submitQueue == queue->queue)
                return planReleaseSignal(true, lastReleaseValue, 0);
            // The game queue's last value is read under the leaf mutex, the lock its submits write it under.
            const std::lock_guard leafLock(leaf);
            return planReleaseSignal(false, 0, lastCallReleaseValue);
        }
        // With pacing diagnostics enabled, stores one emulated acquire's release wait value, tail
        // value and time for the stall probe. The caller checks the profile first.
        void noteAcquireProbe(uint32_t applicationIndex, uint64_t waitValue, uint64_t tailValue);
        // Stores a failing result as the sticky error, then wakes an application acquire
        // blocked on the ring. The store comes first, so the woken acquire returns this error.
        void failSticky(VkResult error) noexcept {
            sticky.store(error);
            ring.abort();
        }
    };
}

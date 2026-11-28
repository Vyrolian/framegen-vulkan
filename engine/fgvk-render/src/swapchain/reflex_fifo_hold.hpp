/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "swapchain/reflex_frame_limit.hpp"
#include "swapchain/release_gate.hpp"

#include <atomic>
#include <chrono>
#include <cstdint>
#include <memory>
#include <algorithm>
#include <mutex>
#include <unordered_map>
#include <utility>

#include <vulkan/vulkan_core.h>

namespace fgvk::layer {

// TF3b/TF3c: the game holds at its Reflex sleep while the worker has a backlog. With Reflex on, the game paces in the latency
// sleep, not in the present calls, so the TF3 flag never reaches it. The sleep's own wait (vkWaitSemaphores on the sleep
// signal, which vkd3d runs after releasing its low-latency lock) is where the backlog is read: the game wakes about 10 ms after
// vkLatencySleepNV, by when the next frame has usually been handed to the layer. The hold then waits for the generated outputs
// of the frame before the newest pending one, the calm wake point, while that frame or the newest one is unsent and ready.
// See FifoSleepHold.

// One swapchain's sleep state: the latest latency sleep signal, the swapchain's backlog (set by each present; null when the
// present is not true FIFO, so no sleep holds), and, with the pacing profile only, the hold the last sleep wait took.
struct ReflexFifoHold {
    std::mutex mutex;
    // The latest latency sleep's signal, recorded after the lower call succeeded (null: none recorded yet).
    VkSemaphore sleepSemaphore{};
    uint64_t sleepValue{};
    std::shared_ptr<FifoSleepHold> hold;
    // Pacing profile only: the batch the last sleep wait held for (0: none) and its time. The next sleep record reports it.
    uint64_t heldSeq{};
    FifoSleepHold::Clock::duration heldTime{};

    // Present path: the backlog of this present (null when it is not true FIFO).
    void setHold(std::shared_ptr<FifoSleepHold> next) {
        const std::lock_guard lock(mutex);
        hold = std::move(next);
    }
    [[nodiscard]] std::shared_ptr<FifoSleepHold> holdState() {
        const std::lock_guard lock(mutex);
        return hold;
    }
    // A wait on `semaphore` at `value` is the recorded sleep's wait: the same semaphore, at the recorded value or later.
    [[nodiscard]] bool isSleepWait(const VkSemaphore semaphore, const uint64_t value) {
        const std::lock_guard lock(mutex);
        return sleepSemaphore && sleepSemaphore == semaphore && value >= sleepValue;
    }
    void noteHeld(const uint64_t seq, const FifoSleepHold::Clock::duration time) {
        const std::lock_guard lock(mutex);
        heldSeq = seq;
        heldTime = time;
    }
};

// One ReflexFifoHold per application swapchain handle. The swapchain caches its entry at its first present, as it does for
// the Reflex frame limit. The sleep signal is recorded with find (never create), so only a managed swapchain has one.
using ReflexFifoHoldRegistry = ReflexSwapchainRegistry<ReflexFifoHold>;

// Latency sleep semaphore -> entry, for the sleep wait in the vkWaitSemaphores wrapper, which has no swapchain. The count is zero
// until a sleep is recorded, so every other wait costs one relaxed load and takes no lock.
class ReflexSleepSemaphores {
public:
    [[nodiscard]] static std::shared_ptr<ReflexFifoHold> find(const VkSemaphore semaphore) {
        auto& self = instance();
        if (self.count.load(std::memory_order_relaxed) == 0) return {};
        const std::lock_guard lock(self.mutex);
        const auto found = self.entries.find(semaphore);
        return found == self.entries.end() ? std::shared_ptr<ReflexFifoHold>{} : found->second;
    }
    // Drops `previous` when it still names `entry`, then maps `next` to `entry`. A null handle is skipped.
    static void replace(const VkSemaphore previous, const VkSemaphore next,
            const std::shared_ptr<ReflexFifoHold>& entry) {
        auto& self = instance();
        const std::lock_guard lock(self.mutex);
        if (previous) {
            const auto found = self.entries.find(previous);
            if (found != self.entries.end() && found->second == entry) self.entries.erase(found);
        }
        if (next) self.entries[next] = entry;
        self.count.store(self.entries.size(), std::memory_order_relaxed);
    }

private:
    static ReflexSleepSemaphores& instance() {
        static ReflexSleepSemaphores index;
        return index;
    }
    std::atomic<size_t> count{};
    std::mutex mutex;
    std::unordered_map<VkSemaphore, std::shared_ptr<ReflexFifoHold>> entries;
};

// After myvkLatencySleepNV's lower call succeeded: the sleep of `swapchain` signals `semaphore` at `value`. Never blocks.
inline void noteReflexSleepSignal(const VkSwapchainKHR swapchain, const VkSemaphore semaphore, const uint64_t value) {
    const auto entry = ReflexFifoHoldRegistry::find(swapchain);
    if (!entry) return;
    VkSemaphore previous{};
    {
        const std::lock_guard lock(entry->mutex);
        previous = entry->sleepSemaphore;
        entry->sleepSemaphore = semaphore;
        entry->sleepValue = value;
    }
    ReflexSleepSemaphores::replace(previous, semaphore, entry);
}

// The entry whose recorded sleep a wait on `info` is: one semaphore, the recorded one, at the recorded value or later. Null for
// every other wait.
[[nodiscard]] inline std::shared_ptr<ReflexFifoHold> reflexSleepWait(const VkSemaphoreWaitInfo* info) {
    if (!info || info->semaphoreCount != 1 || !info->pSemaphores || !info->pValues) return {};
    const auto entry = ReflexSleepSemaphores::find(info->pSemaphores[0]);
    if (!entry || !entry->isSleepWait(info->pSemaphores[0], info->pValues[0])) return {};
    return entry;
}

// What one sleep wait held: the batch it waited for (0: no hold) and the time it held (zero unless measured).
struct FifoSleepWait {
    uint64_t seq{};
    FifoSleepHold::Clock::duration time{};
};

// TF3c: a batch's readiness, by one zero-timeout poll of its readiness wait (its generated frames done on the GPU). No wait
// counts as ready. Nothing blocks here.
[[nodiscard]] inline bool fifoReadinessReached(const FifoSleepHold::ReadyWait& ready) {
    if (!ready.wait) return true;
    const uint64_t value = ready.value;
    const VkSemaphoreWaitInfo info{
        .sType = VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO,
        .semaphoreCount = 1,
        .pSemaphores = &ready.semaphore,
        .pValues = &value,
    };
    return ready.wait(ready.device, &info, 0) == VK_SUCCESS;
}

// TF3b/TF3c: after the sleep's lower wait succeeded. With a candidate P (FifoSleepHold::Candidate) whose generated outputs are
// not all finished, holds if P has no output sent and is ready, or else if N has no output sent and is ready. P is polled
// first, and N only when P gives no reason to hold. Holds until P's generated outputs have all finished, the hold stops,
// `limit` (the caller's timeout end) passes, or ReleaseGate::maxDelay passes, whichever is first. Returns P's batch number
// as the held batch, 0 for no hold. A batch that is not ready is not held for, and nothing waits on it: its generated frames
// still run on the GPU, and the game would only lose time to them. `measure` (the pacing profile) times the hold; with it
// off, no clock is read beyond the deadline.
[[nodiscard]] inline FifoSleepWait holdForFifoBacklog(FifoSleepHold& hold, const FifoSleepHold::Clock::time_point limit,
        const bool measure) {
    const auto candidate = hold.snapshot();
    if (!candidate.seq || hold.generatedDoneAtLeast(candidate.seq)) return {};
    const bool holdForPrevious = candidate.previousUnstarted && fifoReadinessReached(candidate.previousReady);
    if (!holdForPrevious && !(candidate.newestUnstarted && fifoReadinessReached(candidate.newestReady))) return {};
    const auto started = measure ? FifoSleepHold::Clock::now() : FifoSleepHold::Clock::time_point{};
    hold.waitForGenerated(candidate.seq, std::min(limit, FifoSleepHold::Clock::now() + ReleaseGate::maxDelay));
    if (!measure) return {candidate.seq, {}};
    return {candidate.seq, FifoSleepHold::Clock::now() - started};
}

// The hold the previous sleep wait took, for the next sleep record (pacing profile only). Reset once taken.
[[nodiscard]] inline FifoSleepWait takeReflexFifoHeld(const VkSwapchainKHR swapchain) {
    const auto entry = ReflexFifoHoldRegistry::find(swapchain);
    if (!entry) return {};
    const std::lock_guard lock(entry->mutex);
    const auto seq = std::exchange(entry->heldSeq, uint64_t{});
    const auto time = std::exchange(entry->heldTime, FifoSleepHold::Clock::duration{});
    return {seq, time};
}

// Destroy of `swapchain`: ends its backlog (sleep waiters return at once) and drops its sleep semaphore and entry.
inline void eraseReflexFifoHold(const VkSwapchainKHR swapchain) {
    if (const auto entry = ReflexFifoHoldRegistry::find(swapchain)) {
        VkSemaphore previous{};
        std::shared_ptr<FifoSleepHold> hold;
        {
            const std::lock_guard lock(entry->mutex);
            previous = std::exchange(entry->sleepSemaphore, VkSemaphore{});
            hold = entry->hold;
        }
        ReflexSleepSemaphores::replace(previous, VkSemaphore{}, entry);
        if (hold) hold->stop();
    }
    ReflexFifoHoldRegistry::erase(swapchain);
}

}

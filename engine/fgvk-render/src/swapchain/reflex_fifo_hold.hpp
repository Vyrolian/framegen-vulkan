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
#include <thread>
#include <unordered_map>
#include <utility>

#include <vulkan/vulkan_core.h>

namespace fgvk::layer {

// TF3b: the game holds at its Reflex sleep while the worker has a backlog. With Reflex on, the game paces in the latency sleep,
// not in the present calls, so the TF3 flag never reaches it. The sleep is the point where the backlog is visible: a frame
// the layer already has, with no output finished for it. The sleep's own wait (vkWaitSemaphores on the sleep signal, which vkd3d
// runs after releasing its low-latency lock) holds the game until the screen has taken an output from that backlog. See
// FifoSleepHold.
//
// TF5: in true FIFO the layer also holds the cap itself, after that backlog hold, on a grid of the cap interval (holdForScreenCap).
// The driver's Reflex limiter gets only the application's interval then (reflexMinimumIntervalUs), so its fixed grid cannot
// snap back after a hold.

// What the screen-timed cap hold after a sleep wait did (holdForScreenCap). `time` is zero unless measured. `reanchored` is set
// when the grid restarted at the call instead of waiting for it.
struct ScreenCapWait {
    FifoSleepHold::Clock::duration time{};
    bool reanchored{};
};

// What one sleep wait held: the batch it waited for (0: no hold), the time that hold took and the cap hold after it. The times
// are zero unless measured (the pacing profile).
struct FifoSleepWait {
    uint64_t seq{};
    FifoSleepHold::Clock::duration time{};
    ScreenCapWait cap{};
};

// One swapchain's sleep state: the latest latency sleep signal, the swapchain's backlog (set by each present; null when the
// present is not true FIFO, so no sleep holds), the layer's cap interval for the screen-timed grid (TF5), and, with the pacing
// profile only, the hold the last sleep wait took.
struct ReflexFifoHold {
    std::mutex mutex;
    // The latest latency sleep's signal, recorded after the lower call succeeded (null: none recorded yet).
    VkSemaphore sleepSemaphore{};
    uint64_t sleepValue{};
    std::shared_ptr<FifoSleepHold> hold;
    // TF5: the cap interval the layer holds the game to after the backlog hold (zero: no layer cap) and the next screen-timed
    // release point (time_point{}: none). A release point is never the clock's epoch, since it is a call's time plus an interval.
    FifoSleepHold::Clock::duration capInterval{};
    FifoSleepHold::Clock::time_point target{};
    // Pacing profile only: what the last sleep wait held. The next sleep record reports it.
    FifoSleepWait held{};

    // Present path: the backlog of this present (null when it is not true FIFO) and the cap interval the layer holds to (zero
    // when there is no cap). Without a cap there is no grid, so the next release point is reset to none.
    void setHold(std::shared_ptr<FifoSleepHold> next, const FifoSleepHold::Clock::duration interval) {
        const std::lock_guard lock(mutex);
        hold = std::move(next);
        capInterval = interval;
        if (interval <= FifoSleepHold::Clock::duration::zero()) target = {};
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
    void noteHeld(const FifoSleepWait& wait) {
        const std::lock_guard lock(mutex);
        held = wait;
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

// TF3b: after the sleep's lower wait succeeded. Holds while the newest unstarted true-FIFO batch is ready, until the screen has
// taken an output from it or from a newer batch (its firstDone), the hold stops, `limit` (the caller's timeout end) passes, or
// ReleaseGate::maxDelay passes, whichever is first. Ready means its readiness wait (its generated frames done on the GPU) returns
// VK_SUCCESS on a zero-timeout poll; a batch with no readiness wait is ready. A batch that is not ready is not held for, and
// nothing waits on it: its generated frames still run on the GPU, and the game would only lose time to them. `measure` (the
// pacing profile) times the hold; with it off, no clock is read beyond the deadline.
[[nodiscard]] inline FifoSleepWait holdForFifoBacklog(FifoSleepHold& hold, const FifoSleepHold::Clock::time_point limit,
        const bool measure) {
    const auto unstarted = hold.snapshot();
    if (!unstarted.seq) return {};
    const auto& ready = unstarted.ready;
    if (ready.wait) {
        const uint64_t value = ready.value;
        const VkSemaphoreWaitInfo info{
            .sType = VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO,
            .semaphoreCount = 1,
            .pSemaphores = &ready.semaphore,
            .pValues = &value,
        };
        if (ready.wait(ready.device, &info, 0) != VK_SUCCESS) return {};
    }
    const auto started = measure ? FifoSleepHold::Clock::now() : FifoSleepHold::Clock::time_point{};
    hold.waitForFirstOutput(unstarted.seq, std::min(limit, FifoSleepHold::Clock::now() + ReleaseGate::maxDelay));
    if (!measure) return {unstarted.seq, {}};
    return {unstarted.seq, FifoSleepHold::Clock::now() - started};
}

// TF5: after holdForFifoBacklog, in the same sleep wait. Holds the game to the layer's screen-timed cap grid: the release point
// `target` is one cap interval after the previous one, so the grid does not drift with the wake-up lateness of each sleep. The
// grid re-anchors to this call, without waiting, when the backlog hold held (`heldForBacklog`: the screen had no space), when there
// is no grid yet, or when the game is more than one interval past the grid. With no cap interval it does nothing. The wait ends at
// `limit` (the caller's timeout end) if that comes first, and then the grid stays where it was. Fields are read and written under
// the entry's mutex, which is released before the sleep. `measure` (the pacing profile) times the sleep; the clock is read for the
// decision either way.
[[nodiscard]] inline ScreenCapWait holdForScreenCap(ReflexFifoHold& entry, const bool heldForBacklog,
        const FifoSleepHold::Clock::time_point limit, const bool measure) {
    using Clock = FifoSleepHold::Clock;
    Clock::time_point release{};
    {
        const std::lock_guard lock(entry.mutex);
        if (entry.capInterval <= Clock::duration::zero()) return {};
        const auto now = Clock::now();
        if (heldForBacklog || entry.target == Clock::time_point{} || now > entry.target + entry.capInterval) {
            entry.target = now + entry.capInterval;
            return {.reanchored = true};
        }
        release = entry.target;
    }
    const bool reached = release <= limit;
    const auto started = measure ? Clock::now() : Clock::time_point{};
    std::this_thread::sleep_until(std::min(release, limit));
    {
        const std::lock_guard lock(entry.mutex);
        if (reached && entry.target == release) entry.target = release + entry.capInterval;
    }
    if (!measure) return {};
    return {.time = Clock::now() - started};
}

// The hold the previous sleep wait took, for the next sleep record (pacing profile only). Reset once taken.
[[nodiscard]] inline FifoSleepWait takeReflexFifoHeld(const VkSwapchainKHR swapchain) {
    const auto entry = ReflexFifoHoldRegistry::find(swapchain);
    if (!entry) return {};
    const std::lock_guard lock(entry->mutex);
    return std::exchange(entry->held, FifoSleepWait{});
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

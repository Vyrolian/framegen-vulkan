/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "swapchain/reflex_frame_limit.hpp"
#include "swapchain/release_gate.hpp"
#include "swapchain/screen_frames.hpp"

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

// SG1: the game's Reflex sleep waits for the screen. In true FIFO on native Wayland with the reader running, the sleep's own wait
// (vkWaitSemaphores on the sleep signal, which vkd3d runs after releasing its low-latency lock) returns only once the screen has
// shown an output of the frame two before the one the game starts next (holdForScreenFrames). The driver's Reflex frame
// limit keeps the cap as before. The gate waits on a count of outputs, not on a time, so the driver's Reflex limiter catching up
// after a hold cannot undo it.

// What one sleep wait's screen gate held: the source it waited for (0: no gate) and the time it took. The time is zero unless
// measured (the pacing profile).
struct ScreenGateWait {
    uint64_t source{};
    ReleaseGate::Clock::duration time{};
};

// One swapchain's sleep state: the latest latency sleep signal, the screen frames the sleep waits for with the context and the
// newest source the present path handed to the layer (null frames: no gate, when the present is not true FIFO on native Wayland
// with the reader running), and, with the pacing profile only, what the last sleep wait's gate held.
struct ReflexFifoHold {
    std::mutex mutex;
    // The latest latency sleep's signal, recorded after the lower call succeeded (null: none recorded yet).
    VkSemaphore sleepSemaphore{};
    uint64_t sleepValue{};
    // The gate state of the latest present: the swapchain's frames, its frame-generation context and the source of the present.
    std::shared_ptr<ScreenFrames> frames;
    uint64_t gateContext{};
    uint64_t gateNewest{};
    // Pacing profile only: what the last sleep wait's gate held. The next sleep record reports it.
    ScreenGateWait held{};

    // Present path: the gate state of this present. Cheap: one lock, the shared pointer is copied and no memory is allocated.
    void setGate(const std::shared_ptr<ScreenFrames>& next, const uint64_t context, const uint64_t newest) {
        const std::lock_guard lock(mutex);
        frames = next;
        gateContext = context;
        gateNewest = newest;
    }
    // A wait on `semaphore` at `value` is the recorded sleep's wait: the same semaphore, at the recorded value or later.
    [[nodiscard]] bool isSleepWait(const VkSemaphore semaphore, const uint64_t value) {
        const std::lock_guard lock(mutex);
        return sleepSemaphore && sleepSemaphore == semaphore && value >= sleepValue;
    }
    void noteHeld(const ScreenGateWait& wait) {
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

// SG1: after the sleep's lower wait succeeded. Holds until the screen has shown an output of source gateNewest - 1 in the gate's
// context (ScreenFrames::waitShown), the caller's timeout end `limit` passes, or ReleaseGate::maxDelay passes, whichever is first.
// Nothing is held with no frames or before the present path has handed a source. The gate's fields are read under the entry's
// mutex, which is released before the wait. `measure` (the pacing profile) times the wait; with it off no clock is read beyond
// the deadline.
[[nodiscard]] inline ScreenGateWait holdForScreenFrames(ReflexFifoHold& entry, const ReleaseGate::Clock::time_point limit,
        const bool measure) {
    using Clock = ReleaseGate::Clock;
    std::shared_ptr<ScreenFrames> frames;
    uint64_t context{};
    uint64_t newest{};
    {
        const std::lock_guard lock(entry.mutex);
        frames = entry.frames;
        context = entry.gateContext;
        newest = entry.gateNewest;
    }
    if (!frames || newest < 1) return {};
    const uint64_t source = newest - 1;
    const auto started = measure ? Clock::now() : Clock::time_point{};
    static_cast<void>(frames->waitShown(context, source, std::min(limit, Clock::now() + ReleaseGate::maxDelay)));
    if (!measure) return {.source = source};
    return {.source = source, .time = Clock::now() - started};
}

// The gate the previous sleep wait held, for the next sleep record (pacing profile only). Reset once taken.
[[nodiscard]] inline ScreenGateWait takeReflexFifoHeld(const VkSwapchainKHR swapchain) {
    const auto entry = ReflexFifoHoldRegistry::find(swapchain);
    if (!entry) return {};
    const std::lock_guard lock(entry->mutex);
    return std::exchange(entry->held, ScreenGateWait{});
}

// Destroy of `swapchain`: ends its screen gate (sleep waiters return at once) and drops its sleep semaphore and entry.
inline void eraseReflexFifoHold(const VkSwapchainKHR swapchain) {
    if (const auto entry = ReflexFifoHoldRegistry::find(swapchain)) {
        VkSemaphore previous{};
        std::shared_ptr<ScreenFrames> frames;
        {
            const std::lock_guard lock(entry->mutex);
            previous = std::exchange(entry->sleepSemaphore, VkSemaphore{});
            frames = std::exchange(entry->frames, std::shared_ptr<ScreenFrames>{});
            entry->gateContext = 0;
            entry->gateNewest = 0;
        }
        ReflexSleepSemaphores::replace(previous, VkSemaphore{}, entry);
        if (frames) frames->stop();
    }
    ReflexFifoHoldRegistry::erase(swapchain);
}

}

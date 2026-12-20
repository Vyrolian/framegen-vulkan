/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include <algorithm>
#include <array>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <mutex>

#include <vulkan/vulkan_core.h>

namespace fgvk::layer {

// VKD3D waits for this exact timeline value on the calling thread after
// vkLatencySleepNV returns. Consume the association on the first wait only.
struct ReflexSleepWait {
    VkDevice device{};
    VkSwapchainKHR swapchain{};
    VkSemaphore semaphore{};
    uint64_t value{};
    std::chrono::steady_clock::time_point started{};

    VkSwapchainKHR take(VkDevice caller, const VkSemaphoreWaitInfo* info, uint64_t timeout, VkResult result) {
        const auto key = swapchain;
        swapchain = VK_NULL_HANDLE;
        if (result != VK_SUCCESS || caller != device || timeout != UINT64_MAX || !info ||
                info->flags || info->semaphoreCount != 1 || !info->pSemaphores || !info->pValues ||
                info->pSemaphores[0] != semaphore || info->pValues[0] != value)
            return VK_NULL_HANDLE;
        return key;
    }
};

// Track simulation order, not the numerical distance between application IDs. Only
// a successful batch readiness wait proves that the GPU has caught up to an ID.
class ReflexDepth {
public:
    using Clock = std::chrono::steady_clock;

    void simulation(uint64_t id) {
        if (!id || id <= recent.front()) *this = {};
        std::move_backward(recent.begin(), recent.end() - 1, recent.end());
        recent.front() = id;
    }

    void ready(uint64_t id, Clock::time_point now) {
        if (id <= completed || std::find(recent.begin(), recent.end(), id) == recent.end()) return;
        completed = id;
        lastReady = now;
    }

    // Before simulation N, a healthy pipeline can still be finishing N-2. Only
    // intervene after two distinct fast sleeps with even N-3 unfinished. Once
    // draining, leave N-1 in flight until Reflex or the GPU catches up naturally.
    uint64_t target(Clock::time_point now, Clock::duration elapsed) {
        if (!completed || now - lastReady > std::chrono::milliseconds{80} ||
                elapsed >= std::chrono::milliseconds{1} || recent[1] <= completed) {
            suspect = 0;
            draining = false;
            return 0;
        }
        if (!draining) {
            if (recent[2] <= completed) {
                suspect = 0;
                return 0;
            }
            if (!suspect || suspect != recent[1]) {
                suspect = recent.front();
                return 0;
            }
            draining = true;
        }
        return recent[1];
    }

    [[nodiscard]] uint64_t progress() const { return completed; }

    // At 70 FPS the first two completions can take more than one 25 ms
    // slice. Keep draining on the next sleep if this slice made progress.
    void timedOut(uint64_t before) {
        if (completed == before) *this = {};
    }

    [[nodiscard]] bool reached(uint64_t id) const { return !completed || completed >= id; }

private:
    std::array<uint64_t, 8> recent{};
    uint64_t completed{}, suspect{};
    Clock::time_point lastReady{};
    bool draining{};
};

class ReflexBacklog {
public:
    using Clock = ReflexDepth::Clock;

    void enable(bool value) {
        const std::lock_guard lock(mutex);
        if (enabled == value) return;
        enabled = value;
        resetLocked();
    }

    void simulation(uint64_t id) {
        const std::lock_guard lock(mutex);
        if (enabled) depth.simulation(id);
    }

    void ready(uint64_t id) {
        const std::lock_guard lock(mutex);
        if (!enabled) return;
        depth.ready(id, Clock::now());
        if (waiting) changed.notify_one();
    }

    // Called after the real semaphore wait, outside the driver sleep call and
    // without queue or swapchain locks. Never depend on future work indefinitely.
    Clock::duration recover(Clock::time_point started) {
        std::unique_lock lock(mutex);
        if (!enabled || waiting) return {};
        const auto now = Clock::now();
        const auto id = depth.target(now, now - started);
        if (!id) return {};
        const auto before = depth.progress();
        waiting = true;
        if (!changed.wait_until(lock, now + std::chrono::milliseconds{25},
                [&] { return depth.reached(id); }))
            depth.timedOut(before);
        waiting = false;
        return Clock::now() - now;
    }

private:
    void resetLocked() {
        depth = {};
        if (waiting) changed.notify_one();
    }
    std::mutex mutex;
    std::condition_variable changed;
    ReflexDepth depth;
    bool enabled{}, waiting{};
};

}

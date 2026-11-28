/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include <chrono>
#include <cstdint>
#include <memory>
#include <vulkan/vulkan_core.h>

#include "swapchain/screen_frames.hpp"
#include "swapchain/screen_samples.hpp"

struct wl_display;
struct wl_surface;

namespace fgvk::layer {

// Opt-in observation of the application's native Wayland surface. Owns its
// proxies/queue, the surface's refresh-phase state and, once startReader() runs,
// its own socket reader thread. Never owns the display, surface or frame pacing
// policy. Until startReader() runs, the application's display reader dispatches
// the queue.
class WaylandPresentationFeedback {
public:
    static std::shared_ptr<WaylandPresentationFeedback> create(wl_display*, wl_surface*, bool diagnostics) noexcept;
    ~WaylandPresentationFeedback();
    // Starts (once) a thread that reads this display's socket and dispatches the private queue as events arrive.
    // Returns true when running; false after stop() or when libwayland lacks the reader functions.
    bool startReader() noexcept;
    void stop() noexcept;
    // WR2: waits until a lower present of `swapchain` with an ID >= `presentId` was presented or discarded, up to `timeout`. True when it was; false on timeout, without a running reader, or after stop(). Lock: the observer mutex only.
    bool waitSettled(VkSwapchainKHR swapchain, uint64_t presentId, std::chrono::nanoseconds timeout) noexcept;
    // WR2: true from startReader() until stop(). Lock: the observer mutex only.
    [[nodiscard]] bool readerRunning() const noexcept;
    // OS1: the ring that presented outputs of this surface are pushed to, held weakly. With an open sink and
    // correction enabled every present asks for feedback. A presented event with a valid
    // timestamp on CLOCK_MONOTONIC is pushed; other clocks give no sample.
    void setScreenSink(std::weak_ptr<ScreenSampleRing> sink) noexcept;
    // SG1: the frames the Reflex sleep gate reads, held weakly. With an open sink every present asks for feedback, and each
    // presented or discarded output of the surface is noted with its context and source (screen_frames.hpp).
    void setFrameSink(std::weak_ptr<ScreenFrames> sink) noexcept;
    // The output refresh in nanoseconds from the last presented feedback; 0 when unknown or variable. Lock-free.
    [[nodiscard]] uint32_t refreshNs() const noexcept;
    // The current-mode rate of the output the surface was last presented on, in mHz; set only while the
    // presented refresh is 0 (VRR); 0 otherwise. Lock-free.
    [[nodiscard]] uint32_t outputMilliHz() const noexcept;
    // feedbackId, when given, receives the feedback this present requested (0 if none).
    static VkResult observe(void* owner, PFN_vkQueuePresentKHR lower, VkQueue queue,
        const VkPresentInfoKHR& info, uint64_t context, uint64_t source, bool generated,
        uint64_t* feedbackId = nullptr) noexcept;
private:
    struct Impl;
    std::unique_ptr<Impl> impl;
    WaylandPresentationFeedback();
};

}

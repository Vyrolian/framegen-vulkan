/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include "swapchain/commit_timing.hpp"
#include "commit-timing-v1.h"
#include "presentation-time.h"

#include <cstdlib>
#include <cstring>
#include <ctime>
#include <iostream>
#include <thread>

namespace dma {
// Lives on the same private event queue as the surface's sync objects.
struct SurfaceTimer {
    const unsigned requested = [] {
        const auto* value = std::getenv("FGVK_DMABUF_COMMIT_LEAD_US");
        return value ? parseCommitLead(value) : 0u;
    }();
    wp_commit_timing_manager_v1* manager{};
    wp_commit_timer_v1* timer{};
    wp_presentation* presentation{};
    uint32_t clockId = UINT32_MAX;
    uint64_t stamped{}, late{};

    void global(wl_registry* registry, uint32_t id, const char* name) {
        if (!requested) return;
        if (!manager && std::strcmp(name, wp_commit_timing_manager_v1_interface.name) == 0)
            manager = static_cast<wp_commit_timing_manager_v1*>(
                wl_registry_bind(registry, id, &wp_commit_timing_manager_v1_interface, 1));
        if (!presentation && std::strcmp(name, wp_presentation_interface.name) == 0) {
            presentation = static_cast<wp_presentation*>(
                wl_registry_bind(registry, id, &wp_presentation_interface, 1));
            static const wp_presentation_listener listener{
                [](void* data, wp_presentation*, uint32_t clock) {
                    static_cast<SurfaceTimer*>(data)->clockId = clock;
                }};
            if (presentation) wp_presentation_add_listener(presentation, &listener, this);
        }
    }

    void activate(wl_surface* surface) {
        if (!requested || timer) return;
        if (manager && clockId == CLOCK_MONOTONIC)
            timer = wp_commit_timing_manager_v1_get_timer(manager, surface);
        std::cerr << "framegen-vulkan: DMA-BUF commit timing active=" << bool(timer)
                  << " protocol=" << bool(manager) << " clock=" << clockId
                  << " lead_us=" << leadUs() << '\n';
    }
    unsigned leadUs() const { return timer ? requested : 0; }

    void stamp() {
        const auto target = CommitTarget::current;
        if (!timer || target == CommitClock::time_point{}) return;
        // Transfer only a short relative interval between clock epochs.
        const auto sampled = CommitClock::now();
        timespec now{};
        if (clock_gettime(CLOCK_MONOTONIC, &now) != 0) {
            std::this_thread::sleep_until(target);
            return;
        }
        const auto left = std::chrono::duration_cast<std::chrono::nanoseconds>(target - sampled);
        if (left.count() <= 0) {
            ++late;
            return;
        }
        const uint64_t ns = uint64_t(now.tv_nsec) + uint64_t(left.count());
        const uint64_t sec = uint64_t(now.tv_sec) + ns / 1000000000;
        wp_commit_timer_v1_set_timestamp(timer, uint32_t(sec >> 32), uint32_t(sec), uint32_t(ns % 1000000000));
        ++stamped;
    }

    void destroy() {
        if (timer) {
            std::cerr << "framegen-vulkan: DMA-BUF commit timing stamped=" << stamped << " late=" << late << '\n';
            wp_commit_timer_v1_destroy(timer);
        }
        if (manager) wp_commit_timing_manager_v1_destroy(manager);
        if (presentation) wp_presentation_destroy(presentation);
    }
};
} // namespace dma

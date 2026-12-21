/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "fgvk-common/vulkan/vulkan.hpp"
#include "present_diagnostics.hpp"
#include "presentation_policy.hpp"
#include "swapchain/present/internal.hpp"
#include "swapchain/swapchain.hpp"
#include "wayland_presentation_feedback.hpp"
#include "x11_refresh.hpp"

#include <algorithm>
#include <array>
#include <chrono>
#include <cmath>
#include <cstdint>
#include <iostream>
#include <optional>
#include <span>
#include <vulkan/vulkan_core.h>

using namespace fgvk;
using namespace fgvk::layer;

using namespace fgvk::layer::present_detail;

void Swapchain::updateApplicationRefresh(const vk::Vulkan& vk, VkSwapchainKHR swapchain) {
    // Refresh bounds the automatic cap only. Query on each of the first 64
    // presents, and every 8th after that, until a rate is known; then once per
    // 240 presents, from the owner that already has it.
    const bool query = UncappedAutoCap::refreshQueryDue(this->refreshQuerySource,
        this->applicationRefreshHz > 0);
    ++this->refreshQuerySource;
    if (query) {
        double refreshHz = 0.0;
        const char* refreshSource = "none";
        const char* branch = "none";
        const bool ownedTiming = this->presentTiming.active();
        int32_t timingResult = 0;
        uint64_t timingDuration = 0;
        uint64_t timingInterval = 0;
#if defined(VK_EXT_present_timing) && defined(VK_KHR_present_id2)
        if (ownedTiming) {
            refreshHz = this->presentTiming.refreshRate(0);
            refreshSource = "owned";
            branch = "owned";
        } else if (this->info.applicationSwapchainTiming) {
            branch = "application";
            if (!this->swapchainTimingProperties)
                this->swapchainTimingProperties = reinterpret_cast<PFN_vkGetSwapchainTimingPropertiesEXT>(
                    vk.fi().GetDeviceProcAddr(vk.dev(), "vkGetSwapchainTimingPropertiesEXT"));
            VkSwapchainTimingPropertiesEXT timing{.sType = VK_STRUCTURE_TYPE_SWAPCHAIN_TIMING_PROPERTIES_EXT};
            uint64_t counter{};
            VkResult timingQuery = VK_ERROR_EXTENSION_NOT_PRESENT;
            if (this->swapchainTimingProperties)
                timingQuery = this->swapchainTimingProperties(vk.dev(), swapchain, &timing, &counter);
            timingResult = static_cast<int32_t>(timingQuery);
            timingDuration = timing.refreshDuration;
            timingInterval = timing.refreshInterval;
            if (timingQuery == VK_SUCCESS) {
                refreshHz = UncappedAutoCap::refreshHzFromTiming(timing.refreshDuration, timing.refreshInterval);
                refreshSource = "application";
                // The driver reports refresh only after presentation feedback
                // was requested; keep the reported timing but distrust it until
                // timeout-0 polls have succeeded.
                if (!this->presentFeedback.confirmed() && !(this->onScreen && this->onScreen->watch().confirmed())) {
                    refreshHz = 0.0;
                    refreshSource = "application-unconfirmed";
                }
            }
        }
#endif
        // An X11 surface whose owned and application timing gave no rate takes the rate its detached
        // creation-time query has published (x11_refresh.cpp), through the same range check. The hz load
        // is acquire, so the source stored before it is visible; zero means not yet known.
        const double x11RefreshHz = this->x11Refresh
            ? this->x11Refresh->hz.load(std::memory_order_acquire) : 0.0;
        if (refreshHz <= 0 && x11RefreshHz > 0) {
            refreshHz = UncappedAutoCap::refreshHzInRange(x11RefreshHz);
            if (refreshHz > 0) {
                branch = "x11-randr";
                refreshSource = this->x11Refresh->source.load(std::memory_order_relaxed);
            }
        }
        // A native Wayland surface with no Vulkan rate takes the output refresh its wp_presentation
        // feedback reported (the observer's lock-free value; 0 until the first presented event).
        if (refreshHz <= 0 && this->info.waylandPresentation) {
            refreshHz = UncappedAutoCap::refreshHzFromWaylandNs(this->info.waylandPresentation->refreshNs());
            if (refreshHz > 0) {
                branch = "wayland-presentation";
                refreshSource = "wp-presentation";
            }
        }
        // Under variable refresh wp_presentation reports 0, so the current-mode rate of the output the
        // feedback named (or the only bound output) is the ceiling; it is 0 while the refresh is known.
        if (refreshHz <= 0 && this->info.waylandPresentation) {
            refreshHz = UncappedAutoCap::refreshHzFromWaylandMilliHz(this->info.waylandPresentation->outputMilliHz());
            if (refreshHz > 0) {
                branch = "wayland-output";
                refreshSource = "wl-output";
            }
        }
        if (refreshHz <= 0)
            refreshSource = "none";
        // The on-screen watcher can also confirm refresh when the application omits IDs.
        const bool feedbackConfirmed = this->presentFeedback.confirmed() ||
            (this->onScreen && this->onScreen->watch().confirmed());
        if (!this->refreshQueryPrinted || timingResult != this->refreshQueryLastResult ||
                timingDuration != this->refreshQueryLastDuration ||
                timingInterval != this->refreshQueryLastInterval ||
                feedbackConfirmed != this->refreshQueryConfirmed) {
            std::clog << "framegen-vulkan: uncapped auto cap refresh query: branch=" << branch
                      << " application_timing=" << (this->info.applicationSwapchainTiming ? 1 : 0)
                      << " owned_timing=" << (ownedTiming ? 1 : 0)
                      << " result=" << timingResult
                      << " refresh_duration=" << timingDuration
                      << " refresh_interval=" << timingInterval
                      << " hz=" << refreshHz
                      << " feedback=" << (feedbackConfirmed ? 1 : 0)
                      << " feedback_polls=" << this->presentFeedback.successes()
                      << " presents=" << this->refreshQuerySource << '\n';
            this->refreshQueryLastResult = timingResult;
            this->refreshQueryLastDuration = timingDuration;
            this->refreshQueryLastInterval = timingInterval;
            this->refreshQueryConfirmed = feedbackConfirmed;
            this->refreshQueryPrinted = true;
        }
        if (std::abs(refreshHz - this->applicationRefreshHz) > 0.5) {
            std::clog << "framegen-vulkan: uncapped auto cap refresh: hz=" << refreshHz
                      << " source=" << refreshSource << '\n';
        }
        this->applicationRefreshHz = refreshHz;
    }
}

Swapchain::SourceCap Swapchain::prepareSourceCap(const vk::Vulkan& vk, VkSwapchainKHR swapchain,
        bool detachedOutputTransport) {
    double baseFpsCap = effectiveBaseFpsCap(this->profile);
    this->updateApplicationRefresh(vk, swapchain);
    // Uncapped Fixed frame generation gets an automatic cap so the proven
    // capped path (release gate, worker spacing) runs. A binding user cap wins.
    const double autoCapCeiling = this->applicationRefreshHz > 0 && this->profile.multiplier > 0
        ? this->applicationRefreshHz / static_cast<double>(this->profile.multiplier) : 0.0;
    const bool uncappedAutoCapEligible =
        effectiveFrameGenerationEnabled(this->profile) &&
        !this->recoveryState.orderedAcquireRecovery.active() &&
        detachedOutputTransport && this->profile.multiplier >= 2;
    const bool userCapBinding = baseFpsCap > 0 &&
        (autoCapCeiling <= 0 || baseFpsCap <= autoCapCeiling);
    bool autoCapApplied = false;
    if (uncappedAutoCapEligible && !userCapBinding) {
        const double autoCap = autoCapCeiling;
        if (autoCap > 0) {
            baseFpsCap = autoCap;
            autoCapApplied = true;
        }
        if (std::abs(autoCap - this->uncappedAutoCapLogged) > 0.01) {
            std::clog << "framegen-vulkan: uncapped auto cap: fps=" << autoCap
                      << " ceiling=" << autoCapCeiling
                      << " configured=" << this->profile.base_fps_cap
                      << " reason=refresh" << '\n';
            this->uncappedAutoCapLogged = autoCap;
        }
    } else {
        this->uncappedAutoCapLogged = 0.0;
    }
    const bool autoCapRetune = autoCapApplied && this->uncappedAutoCapApplied;
    this->uncappedAutoCapApplied = autoCapApplied;
    if (this->pacingProfile) this->pacingProfile->policy(
        baseFpsCap,
        this->currentPresentMode == VK_PRESENT_MODE_FIFO_KHR &&
            this->info.applicationPresentTiming);
    if (this->pacingProfile) this->pacingProfile->settings(
        this->profile.frame_generation_enabled, false,
        this->profile.multiplier, this->profile.base_fps_cap);
    // Frame generation at a cap puts the cap's interval under the application's Reflex limiter, so
    // the game itself holds the cap. Only a changed interval reaches the driver (reflex_frame_limit.hpp).
    this->reflexFrameLimit(swapchain).observe(swapchain, effectiveFrameGenerationEnabled(this->profile), baseFpsCap,
        [&](const ReflexFrameLimit::Forward& forward) {
            const auto setSleepMode = reinterpret_cast<PFN_vkSetLatencySleepModeNV>(
                vk.fi().GetDeviceProcAddr(vk.dev(), "vkSetLatencySleepModeNV"));
            return setSleepMode ? setSleepMode(vk.dev(), swapchain, &forward.info)
                                : VK_ERROR_EXTENSION_NOT_PRESENT;
        });
    // The same cap is the limit of the application's AMD anti-lag request, rounded up (anti_lag_frame_limit.hpp).
    // The device's state is stored here and sent only when the application calls vkAntiLagUpdateAMD.
    this->antiLagFrameLimit(vk.dev()).observe(effectiveFrameGenerationEnabled(this->profile), baseFpsCap);
    return {baseFpsCap, autoCapRetune};
}

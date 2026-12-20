/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "entry/state.hpp"
#include "dma_output.hpp"
#include "fgvk-common/helpers/errors.hpp"
#include "swapchain/present_layout.hpp"
#include "swapchain/retirement.hpp"

#include <algorithm>
#include <iostream>
#include <thread>

namespace fgvk::layer::entry {
    bool finalizeRetiredSwapchain(
            const VkSwapchainKHR swapchain, const uint64_t timeoutNs) {
        const auto retirementLock = lockSwapchainRetirement(
            instance_info->retiredSwapchainsMutex, timeoutNs
        );
        if (!retirementLock.owns_lock())
            return false;
        const auto retired = instance_info->retiredSwapchains.find(swapchain);
        if (retired == instance_info->retiredSwapchains.end())
            return true;
        uint64_t remainingTimeoutNs = timeoutNs;
        const auto now = std::chrono::steady_clock::now();
        if (now < retired->second.notBefore) {
            if (timeoutNs == 0)
                return false;
            const auto delay = std::chrono::duration_cast<
                std::chrono::nanoseconds>(
                    retired->second.notBefore - now
                );
            if (timeoutNs != UINT64_MAX &&
                    static_cast<uint64_t>(delay.count()) > timeoutNs) {
                return false;
            }
            std::this_thread::sleep_for(delay);
            if (timeoutNs != UINT64_MAX)
                remainingTimeoutNs -= static_cast<uint64_t>(delay.count());
        }
        if (retired->second.context &&
                !retired->second.context->waitForPresentRetirement(
                    retired->second.vk.get(), remainingTimeoutNs
                )) {
            return false;
        }
        // Retry retirement on the next call if a rejected real's release is pending.
        if (retired->second.internalImages &&
                retired->second.internalImages->waitForRejectedRealRelease(remainingTimeoutNs) == VK_TIMEOUT) {
            return false;
        }

        auto node = instance_info->retiredSwapchains.extract(retired);
        auto& state = node.mapped();
        // The on-screen watcher is joined before the lower swapchain is destroyed.
        if (state.context) state.context->stopOnScreenProfile();
        state.context.reset();
        state.vk.get().df().DestroySwapchainKHR(
            state.device, swapchain, VK_NULL_HANDLE
        );
        instance_info->retiredSwapchainCount.fetch_sub(
            1, std::memory_order_acq_rel
        );
        return true;
    }

    void collectRetiredSwapchains(
            const VkDevice device, const uint64_t timeoutNs) {
        if (instance_info->retiredSwapchainCount.load(
                std::memory_order_acquire) == 0) {
            return;
        }
        const auto started = std::chrono::steady_clock::now();
        std::vector<VkSwapchainKHR> candidates;
        {
            const std::lock_guard retirementLock(
                instance_info->retiredSwapchainsMutex
            );
            candidates.reserve(instance_info->retiredSwapchains.size());
            for (const auto& [swapchain, retired] :
                    instance_info->retiredSwapchains) {
                if (retired.device == device)
                    candidates.push_back(swapchain);
            }
        }
        for (const auto swapchain : candidates) {
            uint64_t remainingTimeoutNs = timeoutNs;
            if (timeoutNs != UINT64_MAX) {
                const auto elapsed = std::chrono::duration_cast<
                    std::chrono::nanoseconds>(
                        std::chrono::steady_clock::now() - started
                    ).count();
                remainingTimeoutNs = elapsed >=
                        static_cast<int64_t>(timeoutNs)
                    ? 0
                    : timeoutNs - static_cast<uint64_t>(elapsed);
            }
            static_cast<void>(finalizeRetiredSwapchain(
                swapchain, remainingTimeoutNs
            ));
        }
    }

    void collectRetiredSwapchainsAfterPresent(
            const VkQueue queue, const VkPresentInfoKHR& presentInfo) {
        if (instance_info->retiredSwapchainCount.load(
                std::memory_order_acquire) == 0) {
            return;
        }
        const auto queueIdentity = instance_info->queueIdentities.find(queue);
        if (queueIdentity == instance_info->queueIdentities.end())
            return;
        const auto device = queueIdentity->second.device;
        std::vector<VkSwapchainKHR> candidates;
        {
            const auto retirementLock = lockSwapchainRetirement(
                instance_info->retiredSwapchainsMutex, 0
            );
            if (!retirementLock.owns_lock())
                return;
            candidates.reserve(instance_info->retiredSwapchains.size());
            for (const auto& [retiredHandle, retired] :
                    instance_info->retiredSwapchains) {
                if (retired.device != device)
                    continue;
                for (uint32_t index = 0;
                        index < presentInfo.swapchainCount; ++index) {
                    const auto live = layer_info->root.swapchains.find(
                        presentInfo.pSwapchains[index]
                    );
                    if (live &&
                            retiredSwapchainBelongsToSurface(
                                retired.surface, live->surface)) {
                        candidates.push_back(retiredHandle);
                        break;
                    }
                }
            }
        }
        for (const auto swapchain : candidates) {
            static_cast<void>(finalizeRetiredSwapchain(
                swapchain, 0
            ));
        }
    }

    std::optional<VkSwapchainKHR>
    retainedSwapchainBeforeNullOldReplacement(
            const VkDevice device, const VkSurfaceKHR surface,
            const VkSwapchainKHR requestedOldSwapchain) {
        const std::lock_guard retirementLock(
            instance_info->retiredSwapchainsMutex
        );
        std::optional<VkSwapchainKHR> alreadyRetired;
        for (const auto& [swapchain, retired] :
                instance_info->retiredSwapchains) {
            if (!shouldRetireRetainedSwapchainBeforeNullOldReplacement(
                    requestedOldSwapchain,
                    device,
                    surface,
                    retired.device,
                    retired.surface)) {
                continue;
            }
            if (!retired.lowerRetired)
                return swapchain;
            alreadyRetired = swapchain;
        }
        return alreadyRetired;
    }

    void forceFinalizeRetiredSwapchain(
            const VkSwapchainKHR swapchain, const char* const during) {
        const std::lock_guard retirementLock(
            instance_info->retiredSwapchainsMutex
        );
        auto node = instance_info->retiredSwapchains.extract(swapchain);
        if (node.empty())
            return;
        auto& state = node.mapped();
        std::cerr << "framegen-vulkan: forcing pending swapchain retirement during "
                  << during << '\n';
        // The on-screen watcher is joined before the lower swapchain is destroyed.
        if (state.context) state.context->stopOnScreenProfile();
        state.context.reset();
        if (state.internalImages)
            static_cast<void>(state.internalImages->waitForRejectedRealRelease(2'000'000'000ULL));
        state.vk.get().df().DestroySwapchainKHR(
            state.device, swapchain, VK_NULL_HANDLE
        );
        instance_info->retiredSwapchainCount.fetch_sub(
            1, std::memory_order_acq_rel
        );
    }

    void forceFinalizeRetiredSwapchains(const VkDevice device) {
        std::vector<VkSwapchainKHR> candidates;
        {
            const std::lock_guard retirementLock(
                instance_info->retiredSwapchainsMutex
            );
            for (const auto& [swapchain, retired] :
                    instance_info->retiredSwapchains) {
                if (retired.device == device)
                    candidates.push_back(swapchain);
            }
        }
        for (const auto swapchain : candidates)
            forceFinalizeRetiredSwapchain(swapchain, "device destruction");
    }

    void collectRetiredSwapchainsForSurface(const VkSurfaceKHR surface) {
        if (instance_info->retiredSwapchainCount.load(
                std::memory_order_acquire) == 0) {
            return;
        }
        std::vector<VkSwapchainKHR> candidates;
        {
            const std::lock_guard retirementLock(
                instance_info->retiredSwapchainsMutex
            );
            candidates.reserve(instance_info->retiredSwapchains.size());
            for (const auto& [swapchain, retired] :
                    instance_info->retiredSwapchains) {
                if (retiredSwapchainBelongsToSurface(
                        retired.surface, surface)) {
                    candidates.push_back(swapchain);
                }
            }
        }
        // The wait is bounded because a worker still retrying a lower image only stops when its context is destroyed.
        for (const auto swapchain : candidates) {
            if (!finalizeRetiredSwapchain(swapchain, surfaceRetirementTimeoutNs))
                forceFinalizeRetiredSwapchain(swapchain, "surface destruction");
        }
    }

    void myvkDestroySwapchainKHR(
            VkDevice device,
            VkSwapchainKHR swapchain,
            const VkAllocationCallbacks* alloc) {
        const auto& it = instance_info->devices.find(device);
        if (it == instance_info->devices.end())
            return;
        {
            const std::lock_guard retirementLock(
                instance_info->retiredSwapchainsMutex
            );
            if (instance_info->retiredSwapchains.contains(swapchain)) {
                std::cerr << "framegen-vulkan: duplicate deferred swapchain "
                             "destruction ignored\n";
                return;
            }
        }

        const auto live = layer_info->root.swapchains.remove(swapchain);
        if (!live) {
            it->second.df().DestroySwapchainKHR(device, swapchain, alloc);
            return;
        }
        const VkSurfaceKHR surface = live->surface;
        std::unique_lock lock(live->mutex);
        const bool lowerRetired = live->lowerRetired;
        auto context = std::move(live->context);
        live->context.reset();
        lock.unlock();
        std::shared_ptr<InternalSwapchainImages> internalImages;
        {
            const std::lock_guard imagesLock(live->imagesMutex);
            internalImages = std::move(live->images);
        }
        ReflexFrameLimitRegistry::erase(swapchain);
        ReflexPresentAttributionRegistry::erase(swapchain);
        static_cast<void>(takePresentWaitObserver(swapchain));
        if (internalImages) present_layout::unregisterImages(device, internalImages->images());

        if (context && context->presentRetirementEnabled()) {
            if (!alloc) {
                // A native Wayland lower swapchain must not outlive the
                // application's destroy (colour-management lifetime). Destroy it
                // now after its proven retirement; keep the deferred path only
                // if that bounded wait times out.
                if (!retainLowerSwapchainAfterDestroy(
                        surfaceOrigin(surface),
                        layer_info->root.gamescopeSession())) {
                    if (context->waitForPresentRetirement(
                            it->second, 1'000'000'000)) {
                        static std::atomic_bool synchronousLogged{false};
                        if (!synchronousLogged.exchange(true,
                                std::memory_order_relaxed)) {
                            std::cerr << "framegen-vulkan: native Wayland swapchain "
                                         "destroyed synchronously (colour-management "
                                         "lifetime)\n";
                        }
                        // The on-screen watcher is joined before the lower swapchain is destroyed.
                        if (context) context->stopOnScreenProfile();
                        context.reset();
                        if (internalImages)
                            static_cast<void>(internalImages->waitForRejectedRealRelease(2'000'000'000ULL));
                        it->second.df().DestroySwapchainKHR(device, swapchain, alloc);
                        return;
                    }
                    std::cerr << "framegen-vulkan: swapchain retirement timed out "
                                 "on native Wayland; deferring lower destruction\n";
                }
                const auto now = std::chrono::steady_clock::now();
                bool inserted = false;
                {
                    const std::lock_guard retirementLock(
                        instance_info->retiredSwapchainsMutex
                    );
                    inserted = instance_info->retiredSwapchains.emplace(
                            swapchain,
                            InstanceInfo::RetiredSwapchain{
                                .device = device,
                                .surface = surface,
                                .vk = ls::R<vk::Vulkan>(it->second),
                                .context = std::move(context),
                                .notBefore = now + swapchainRetirementGracePeriod,
                                .internalImages = std::move(internalImages),
                                .lowerRetired = lowerRetired,
                            }
                        ).second;
                    if (inserted) {
                        instance_info->retiredSwapchainCount.fetch_add(
                            1, std::memory_order_release
                        );
                    }
                }
                if (!inserted) {
                    std::cerr << "framegen-vulkan: duplicate deferred swapchain "
                                 "retirement ignored\n";
                    return;
                }
                return;
            }
        }

        // A custom allocator cannot be retained because its pUserData lifetime
        // ends with this call. The same synchronous wait also covers
        // layer-owned fences recorded before an upstream present-fence owner
        // was observed. A valid owner has already made this wait immediately
        // satisfiable before requesting destruction.
        if (context && !context->waitForPresentRetirement(
                it->second, UINT64_MAX)) {
            std::cerr << "framegen-vulkan: synchronous swapchain retirement "
                         "failed; forwarding lower destruction without a "
                         "completed layer-owned fence\n";
        }
        // The on-screen watcher is joined before the lower swapchain is destroyed.
        if (context) context->stopOnScreenProfile();
        context.reset();
        if (internalImages)
            static_cast<void>(internalImages->waitForRejectedRealRelease(2'000'000'000ULL));
        it->second.df().DestroySwapchainKHR(device, swapchain, alloc);
    }
}

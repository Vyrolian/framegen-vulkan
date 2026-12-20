/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "entry/state.hpp"
#include "dma_output.hpp"
#include "fgvk-common/helpers/errors.hpp"
#include "pnext_chain.hpp"
#include "present_diagnostics.hpp"
#include "swapchain/create_policy.hpp"
#include "swapchain/low_latency.hpp"
#include "swapchain/present_layout.hpp"
#include "swapchain/present_marker.hpp"
#include "swapchain/release_gate.hpp"
#include "swapchain/retirement.hpp"
#include "swapchain/submit_tag_tracker.hpp"

#include <algorithm>
#include <iostream>
#include <span>
#include <sstream>

namespace fgvk::layer::entry {
    // Defined after the acquire helpers, which it shares with the lower path.
    VkResult presentInternalSwapchainImage(Swapchain& context, vk::Vulkan& vk,
        VkQueue queue, VkSwapchainKHR swapchain,
        const std::shared_ptr<InternalSwapchainImages>& internal,
        const VkPresentInfoKHR& presentInfo, uint32_t presentIndex,
        present_diagnostics::Clock::time_point livePresentEntered, bool privateWork);

    void signalPresentFence(const vk::Vulkan& vk, VkQueue caller, VkFence fence, bool privateWork) {
        if (fence == VK_NULL_HANDLE)
            return;
        if (privateWork) {
            const VkSubmitInfo empty{.sType = VK_STRUCTURE_TYPE_SUBMIT_INFO};
            static_cast<void>(vk.submit(empty, fence));
        } else {
            static_cast<void>(signalUnforwardedPresentFence(vk.df().QueueSubmit, caller, fence));
        }
    }

    VkResult myvkQueuePresentKHRBody(VkQueue queue, const VkPresentInfoKHR* info,
            present_diagnostics::Clock::time_point livePresentEntered);
    VkResult myvkQueuePresentKHR(VkQueue queue, const VkPresentInfoKHR* info) {
        const auto livePresentEntered = present_diagnostics::liveReadingsEnabled()
            ? present_diagnostics::Clock::now() : present_diagnostics::Clock::time_point{};
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::QueuePresent);
        // Q1 (engine/docs/QUEUE-HANDOFF.md): for this call the layer's work on this device goes to the queue the
        // application presents on, never to another application queue (vk::PresentQueueScope).
        std::optional<vk::PresentQueueScope> presentQueue;
        if (const auto identity = instance_info->queueIdentities.find(queue);
                identity != instance_info->queueIdentities.end())
            presentQueue.emplace(identity->second.device, identity->second.familyIndex, queue);
        return span.returned(myvkQueuePresentKHRBody(queue, info, livePresentEntered));
    }
    VkResult myvkQueuePresentKHRBody(VkQueue queue, const VkPresentInfoKHR* info,
            const present_diagnostics::Clock::time_point livePresentEntered) {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wunknown-warning-option"
#pragma clang diagnostic ignored "-Wunsafe-buffer-usage"
        // The stall probe's present clock. Only the pacing profile stores it.
        present_diagnostics::noteApplicationPresent();
        present_diagnostics::ApplicationPresentScope timingScope(
            queue, info->swapchainCount == 1 ? info->pSwapchains[0] : VK_NULL_HANDLE,
            info->swapchainCount == 1 ? std::optional<uint32_t>{info->pImageIndices[0]} : std::nullopt
        );
        const auto present = [&]() -> VkResult {
        VkResult result = VK_SUCCESS;
        bool swapchainOutOfDate = false;
        // Configuration polling can replace private resources across surfaces.
        // Complete retained CPU submissions before any such transition.
        const auto queueIdentity = instance_info->queueIdentities.find(queue);
        if (queueIdentity != instance_info->queueIdentities.end()) {
            timingScope.deferredJoinStarted();
            drainDeferredDevice(queueIdentity->second.device, true);
            timingScope.deferredJoinFinished();
        }

        // Binary application wait semaphores belong to the whole present
        // batch and may be consumed only once. The existing per-swapchain FG
        // transport cannot yet preserve that contract for any managed framegen-vulkan
        // context, so reject before submitting any work rather than wait
        // twice, deadlock, or misassociate per-swapchain pNext arrays.
        if (info->swapchainCount > 1) {
            bool containsManagedFgvkContext = false;
            for (uint32_t i = 0; i < info->swapchainCount; ++i) {
                const auto entry = layer_info->root.swapchains.find(info->pSwapchains[i]);
                containsManagedFgvkContext |= entry && entry->managed;
            }
            if (shouldRejectManagedMultiSwapchainPresent(
                    info->swapchainCount, containsManagedFgvkContext)) {
                // Nothing in this batch is presented, so each application present fence is
                // signalled here, through its swapchain's device. A swapchain the layer does not
                // know has no device to submit on.
                for (uint32_t i = 0; i < info->swapchainCount; ++i) {
                    const auto mapping = layer_info->root.swapchains.find(info->pSwapchains[i]);
                    if (mapping)
                        static_cast<void>(signalUnforwardedPresentFence(
                            mapping->vk.df().QueueSubmit, queue,
                            applicationPresentFence(*info, i)));
                }
                constexpr VkResult unsupported =
                    VK_ERROR_UNKNOWN;
                if (info->pResults) {
                    std::fill_n(
                        info->pResults, info->swapchainCount, unsupported
                    );
                }
                std::cerr << "framegen-vulkan: multi-swapchain managed present "
                             "rejected before semaphore consumption; batch "
                             "frame generation and scaling are not supported\n";
                return unsupported;
            }
        }

        // A context that failed after the lower swapchain was created remains
        // a normal application swapchain. Bypass framegen-vulkan for the whole batch so
        // the driver's wait-semaphore and per-swapchain result semantics stay
        // exactly as the application supplied them.
        std::shared_ptr<LiveSwapchain> live;
        for (size_t i = 0; i < info->swapchainCount; ++i) {
            live = layer_info->root.swapchains.find(info->pSwapchains[i]);
            if (!live) return VK_ERROR_INITIALIZATION_FAILED;
            if (live->managed) continue;
            // A native present takes no release token: drop the submit mark a later present would take.
            ReleaseGate::forgetSubmitMark(queue);
            const VkResult nativeResult =
                live->vk.df().QueuePresentKHR(queue, info);
            // A prior managed swapchain may still be retiring on this surface.
            // Preserve native forwarding, then check its completion without waiting.
            collectRetiredSwapchainsAfterPresent(queue, *info);
            return nativeResult;
        }

        // ensure layer config is up to date
        ConfigurationUpdateResult configurationUpdate;
        timingScope.configurationUpdateStarted();
        try {
            configurationUpdate = layer_info->root.update();
        } catch (const std::exception&) {
            configurationUpdate = {}; // retain the last valid configuration
        }
        timingScope.configurationUpdateFinished();

        if (configurationUpdate.reloaded) {
            std::cerr << "framegen-vulkan: updated configuration in place; contexts="
                      << configurationUpdate.liveContextsUpdated << '\n';
            if (configurationUpdate.swapchainRecreationDeferredContexts > 0)
                std::cerr << "framegen-vulkan: configuration changes requiring GPU resource "
                             "reconstruction remain pending until a game-owned "
                             "swapchain recreation; contexts="
                          << configurationUpdate.swapchainRecreationDeferredContexts
                          << '\n';
            if (configurationUpdate.recreationRequestedContexts > 0)
                std::cerr << "framegen-vulkan: live profile-resource changes will request "
                             "game-owned swapchain recreation after the current lower "
                             "present accepts a maintenance1 retirement fence; contexts="
                          << configurationUpdate.recreationRequestedContexts
                          << '\n';
            if (configurationUpdate.processRestartDeferredContexts > 0 ||
                    configurationUpdate.processProfileChangeDeferred) {
                std::cerr << "framegen-vulkan: process-static backend configuration remains "
                             "pending until the game restarts; contexts="
                          << configurationUpdate.processRestartDeferredContexts
                          << "; profile="
                          << configurationUpdate.processProfileChangeDeferred << '\n';
            }
        }

        // present each swapchain
        for (size_t i = 0; i < info->swapchainCount; i++) {
            const auto& swapchain = info->pSwapchains[i];

            // Managed batches have exactly one entry.
            const std::lock_guard contextLock(live->mutex);
            if (!live->context) return VK_ERROR_INITIALIZATION_FAILED;
            // The swapchain's context once it is known, and whether this swapchain took the
            // internal path, which signals its own application fence (presentInternalSwapchainImage).
            Swapchain* presentingContext = nullptr;
            bool internalPresent = false;
            std::optional<vk::PresentQueueScope> privateWork;
            try {
                const auto waitSemaphores = info->waitSemaphoreCount > 0
                    ? std::span<const VkSemaphore>(
                        info->pWaitSemaphores, info->waitSemaphoreCount
                    )
                    : std::span<const VkSemaphore>{};

                auto& context = *live->context;
                presentingContext = &context;
                if (live->alternateQueue && queueIdentity != instance_info->queueIdentities.end() &&
                        queueIdentity->second.familyIndex != live->vk.queueFamilyIndex()) {
                    auto& owned = *live->alternateQueue;
                    privateWork.emplace(live->device, live->vk.queueFamilyIndex(), owned.queue, &owned.mutex);
                }
                if (const auto& internal = live->images) {
                    internalPresent = true;
                    result = presentInternalSwapchainImage(context, live->vk,
                        queue, swapchain, internal, *info, static_cast<uint32_t>(i),
                        livePresentEntered, privateWork.has_value());
                } else {
                    result = context.present(live->vk,
                        queue, swapchain,
                        const_cast<void*>(info->pNext),
                        info->pImageIndices[i],
                        waitSemaphores, livePresentEntered
                    );
                }
                const bool liveProfileRecreationRequested =
                    context.requestLiveProfileResourceRecreationAfterPresent(
                        result
                    );
                const bool orderedAcquireRecoveryRecreationRequested =
                    context.requestOrderedAcquireRecreationAfterPresent(
                        result,
                        !liveProfileRecreationRequested
                    );
                if (liveProfileRecreationRequested ||
                        orderedAcquireRecoveryRecreationRequested) {
                    // This role owns the guarded request only after
                    // Swapchain::present() returned from a successful lower
                    // present. The application's acquired real image has
                    // therefore already reached the presentation engine; make
                    // that proof explicit before replacing the successful
                    // result with the one-shot recreation signal.
                    result = VK_ERROR_OUT_OF_DATE_KHR;
                }
            } catch (const ls::vulkan_error& e) {
                if (e.error() != VK_ERROR_OUT_OF_DATE_KHR) {
                    std::cerr << "framegen-vulkan: swapchain presentation failed:\n";
                    std::cerr << "- " << e.what() << '\n';
                }

                result = e.error();
            } catch (const std::exception& e) {
                std::cerr << "framegen-vulkan: swapchain presentation failed:\n";
                std::cerr << "- " << e.what() << '\n';
                result = VK_ERROR_UNKNOWN;
            }

            // A present whose application chain never reached a lower present or the deferred
            // worker (a throw or early return inside Swapchain::present, or no context at all) signals
            // the application's present fence here, once. A lower present that received it never does.
            if (!internalPresent && (!presentingContext || !presentingContext->applicationChainWasHandedOff()))
                signalPresentFence(live->vk, queue,
                    applicationPresentFence(*info, static_cast<uint32_t>(i)), privateWork.has_value());

            recordPresentResult(*info, i, result);

            if (result == VK_ERROR_OUT_OF_DATE_KHR)
                swapchainOutOfDate = true;
        }

        collectRetiredSwapchainsAfterPresent(queue, *info);

        // Preserve a genuine game/driver out-of-date result, or framegen-vulkan's guarded
        // one-shot live-scaling recreation request, across the present batch.
        return swapchainOutOfDate ? VK_ERROR_OUT_OF_DATE_KHR : result;
        };
        return timingScope.returned(present());
#pragma clang diagnostic pop
    }

    // observeApplication is false when the layer itself performs the lower
    // acquire on the present path, so the deferred join is not counted as an
    // application acquire.
    template<typename Acquire>
    VkResult acquireAfterDeferredPresent(Swapchain& context,
            uint64_t timeout, Acquire&& acquire, bool observeApplication = true) {
        present_diagnostics::bindApplicationAcquireContext(context.diagnosticsId());
        if (!context.hasDeferredPresent()) return acquire(timeout);
        if (observeApplication) context.observeDeferredApplicationAcquire();
        const auto started = std::chrono::steady_clock::now();
        const auto completed = context.completeDeferredPresent(0);
        if (completed != VK_SUCCESS && completed != VK_SUBOPTIMAL_KHR && completed != VK_NOT_READY) return completed;
        // An older finished completion can return success while a newer overlapped
        // batch keeps outputting. Its spare image is still acquirable without a join.
        if (completed == VK_NOT_READY || context.deferredPresentPending()) {
            const auto polled = context.pollDeferredAcquire([&] { return acquire(0); });
            if (polled != VK_NOT_READY && polled != VK_TIMEOUT)
                return polled == VK_SUCCESS && completed == VK_SUBOPTIMAL_KHR ? VK_SUBOPTIMAL_KHR : polled;
        }
        if (context.deferredOverlapPending()) {
            auto remaining = timeout;
            if (remaining != UINT64_MAX) {
                const auto elapsed = std::chrono::duration_cast<std::chrono::nanoseconds>(
                    std::chrono::steady_clock::now() - started).count();
                remaining -= std::min(remaining, static_cast<uint64_t>(std::max<int64_t>(0, elapsed)));
            }
            const auto result = context.waitDeferredAcquire(remaining, [&] { return acquire(0); });
            return result == VK_SUCCESS && completed == VK_SUBOPTIMAL_KHR ? VK_SUBOPTIMAL_KHR : result;
        }
        const auto deferred = context.completeDeferredPresent(timeout, true);
        if (deferred != VK_SUCCESS && deferred != VK_SUBOPTIMAL_KHR) return deferred;
        if (timeout != UINT64_MAX) {
            const auto elapsed = std::chrono::duration_cast<std::chrono::nanoseconds>(
                std::chrono::steady_clock::now() - started).count();
            timeout -= std::min(timeout, static_cast<uint64_t>(std::max<int64_t>(0, elapsed)));
        }
        const auto result = acquire(timeout);
        return result == VK_SUCCESS && deferred == VK_SUBOPTIMAL_KHR ? deferred : result;
    }

    // The application presents a private image. The real output's lower acquire,
    // copy and present happen on the deferred worker at the output deadline, or
    // synchronously when the present is not deferred. The descriptor carries
    // what either path needs. A copy that was never handed off releases the
    // image here, and the swapchain turns OUT_OF_DATE so the game recreates it.
    VkResult presentInternalSwapchainImage(Swapchain& context, vk::Vulkan& vk,
            const VkQueue queue, const VkSwapchainKHR swapchain,
            const std::shared_ptr<InternalSwapchainImages>& internal,
            const VkPresentInfoKHR& presentInfo, const uint32_t presentIndex,
            const present_diagnostics::Clock::time_point livePresentEntered, const bool privateWork) {
        InternalSwapchainImages& images = *internal;
        const uint32_t applicationIndex = presentInfo.pImageIndices[presentIndex];
        const auto applicationWaits = presentInfo.waitSemaphoreCount > 0
            ? std::span<const VkSemaphore>(
                presentInfo.pWaitSemaphores, presentInfo.waitSemaphoreCount)
            : std::span<const VkSemaphore>{};
        const auto releaseQueue = privateWork ? VK_NULL_HANDLE : queue;
        if (!images.isAcquired(applicationIndex)) {
            signalPresentFence(vk, queue, applicationPresentFence(presentInfo, presentIndex), privateWork);
            return VK_ERROR_VALIDATION_FAILED_EXT;
        }
        if (const VkResult sticky = images.stickyError(); sticky != VK_SUCCESS) {
            // The waits are consumed on the private queue, so the fence follows them there.
            const auto drained = images.consumeWithoutCopy(applicationIndex, applicationWaits,
                applicationPresentFence(presentInfo, presentIndex));
            return drained == VK_SUCCESS ? sticky : drained;
        }

        images.markPending(applicationIndex);
        InternalPresentImage descriptor{
            .applicationIndex = applicationIndex,
            .image = images.images()[applicationIndex],
            .realSlot = images.lowerImageCount() + applicationIndex,
            .owner = &images,
            .keepAlive = internal,
            .lowerAcquire = [&](const uint64_t timeout, const VkSemaphore semaphore,
                    uint32_t* const index) {
                return acquireAfterDeferredPresent(context, timeout, [&](uint64_t remaining) {
                    // A poll (timeout 0) reports NOT_READY while the slot is busy.
                    const VkResult waited = images.waitLowerAcquireSlot(remaining);
                    if (waited != VK_SUCCESS) return waited;
                    const VkResult lower = vk.df().AcquireNextImageKHR(vk.dev(), swapchain,
                        remaining, semaphore, VK_NULL_HANDLE, index);
                    if (lower == VK_SUCCESS || lower == VK_SUBOPTIMAL_KHR)
                        static_cast<void>(images.commitLowerAcquire());
                    return lower;
                }, false);
            },
        };

        const auto recover = [&] {
            return images.releaseNotHandedOff(releaseQueue, applicationIndex,
                descriptor.outstandingWaits(applicationWaits), applicationPresentFence(presentInfo, presentIndex));
        };
        VkResult result = VK_SUCCESS;
        try {
            result = context.present(vk, queue, swapchain,
                const_cast<void*>(presentInfo.pNext), applicationIndex,
                applicationWaits, livePresentEntered, &descriptor);
        } catch (...) {
            if (!descriptor.handedOff) {
                const auto drained = recover();
                if (drained != VK_SUCCESS) return drained;
            }
            throw;
        }
        // handedOff is the complete record: the lower present with the application chain (or the
        // worker's job for it) exists exactly when it is set. See Swapchain::queuePresentWithRetirementFence.
        if (!descriptor.handedOff) {
            const auto drained = recover();
            if (drained != VK_SUCCESS) return drained;
            return result < 0 ? result : VK_ERROR_OUT_OF_DATE_KHR;
        }
        return result;
    }

    // Native acquire fallback (low_latency; swapchain/low_latency.hpp): an application that
    // waits on no release token starts its next frame at the swapchain's last release point,
    // so its acquire waits for that point. Returns VK_TIMEOUT when the point is past the
    // caller's timeout. Otherwise the timeout is lowered by the time held.
    std::optional<VkResult> holdAcquireForRelease(Swapchain& context, uint64_t& timeout) {
        using Clock = ReleaseGate::Clock;
        const auto now = Clock::now();
        const auto release = context.acquireRelease(now);
        if (!release) return std::nullopt;
        const auto hold = acquireHold(now, *release, timeout);
        if (hold.wait > Clock::duration::zero()) {
            context.noteAcquireHold();
            std::this_thread::sleep_for(hold.wait);
        }
        if (hold.expired) return VK_TIMEOUT;
        context.noteAcquireReleased(Clock::now());
        if (timeout != UINT64_MAX) timeout -= static_cast<uint64_t>(hold.wait.count());
        return std::nullopt;
    }

    template<class LowerAcquire>
    VkResult acquireLiveImage(LiveSwapchain& live, uint64_t timeout, VkSemaphore semaphore,
            VkFence fence, uint32_t* imageIndex, LowerAcquire&& lower) {
        std::unique_lock lock(live.mutex);
        if (live.lowerRetired) return VK_ERROR_OUT_OF_DATE_KHR;
        if (!live.context) {
            lock.unlock();
            return lower(timeout);
        }
        auto& context = *live.context;
        if (const auto held = holdAcquireForRelease(context, timeout)) return *held;
        if (!live.images) {
            if (context.hasDeferredPresent())
                return acquireAfterDeferredPresent(context, timeout, lower);
            present_diagnostics::bindApplicationAcquireContext(context.diagnosticsId());
            lock.unlock();
            return lower(timeout);
        }
        present_diagnostics::bindApplicationAcquireContext(context.diagnosticsId());
        context.observeDeferredApplicationAcquire();
        const auto completed = context.completeDeferredPresent(0);
        if (completed != VK_SUCCESS && completed != VK_SUBOPTIMAL_KHR && completed != VK_NOT_READY)
            return completed;
        // The application owns this swapchain for the call. The ring has
        // its own synchronization. A different surface's drain can proceed.
        lock.unlock();
        return live.images->acquireApplicationImage(timeout, semaphore, fence,
            completed == VK_SUBOPTIMAL_KHR, imageIndex);
    }

    VkResult myvkAcquireNextImageKHRBody(
            VkDevice device, VkSwapchainKHR swapchain, uint64_t timeout,
            VkSemaphore semaphore, VkFence fence, uint32_t* imageIndex);
    VkResult myvkAcquireNextImageKHR(
            VkDevice device, VkSwapchainKHR swapchain, uint64_t timeout,
            VkSemaphore semaphore, VkFence fence, uint32_t* imageIndex) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::AcquireNextImage);
        return span.returned(myvkAcquireNextImageKHRBody(device, swapchain, timeout, semaphore, fence, imageIndex));
    }
    VkResult myvkAcquireNextImageKHRBody(
            VkDevice device, VkSwapchainKHR swapchain, uint64_t timeout,
            VkSemaphore semaphore, VkFence fence, uint32_t* imageIndex) {
        const auto mapping = layer_info->root.swapchains.find(swapchain);
        if (!mapping)
            return VK_ERROR_INITIALIZATION_FAILED;
        return present_diagnostics::observeApplicationAcquire(
            device, swapchain, present_diagnostics::ApplicationFrameApi::AcquireKhr,
            timeout, [&] {
                return acquireLiveImage(*mapping, timeout, semaphore, fence, imageIndex,
                        [&](uint64_t remaining) {
                    return present_diagnostics::observeApplicationAcquireDriver(remaining, [&] {
                        return mapping->vk.df().AcquireNextImageKHR(
                            device, swapchain, remaining, semaphore, fence, imageIndex);
                    }, imageIndex);
                });
            }, imageIndex);
    }

    VkResult myvkAcquireNextImage2KHRBody(VkDevice device,
            const VkAcquireNextImageInfoKHR* info, uint32_t* imageIndex);
    VkResult myvkAcquireNextImage2KHR(VkDevice device,
            const VkAcquireNextImageInfoKHR* info, uint32_t* imageIndex) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::AcquireNextImage2);
        return span.returned(myvkAcquireNextImage2KHRBody(device, info, imageIndex));
    }
    VkResult myvkAcquireNextImage2KHRBody(VkDevice device,
            const VkAcquireNextImageInfoKHR* info, uint32_t* imageIndex) {
        if (!instance_info || !info) return VK_ERROR_INITIALIZATION_FAILED;
        const auto mapping = layer_info->root.swapchains.find(info->swapchain);
        if (!mapping) return VK_ERROR_INITIALIZATION_FAILED;
        const auto lower = mapping->vk.df().AcquireNextImage2KHR;
        if (!lower) return VK_ERROR_EXTENSION_NOT_PRESENT;
        return present_diagnostics::observeApplicationAcquire(
            device, info->swapchain, present_diagnostics::ApplicationFrameApi::AcquireKhr2,
            info->timeout, [&] {
                return acquireLiveImage(*mapping, info->timeout, info->semaphore, info->fence, imageIndex,
                        [&](uint64_t remaining) {
                    auto adjusted = *info;
                    adjusted.timeout = remaining;
                    return present_diagnostics::observeApplicationAcquireDriver(remaining,
                        [&] { return lower(device, &adjusted, imageIndex); }, imageIndex);
                });
            }, imageIndex);
    }
}

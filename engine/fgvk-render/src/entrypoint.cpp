/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "entry/state.hpp"
#include "dma_output.hpp"
#include "fgvk-common/helpers/errors.hpp"
#include "fgvk-common/vulkan/device_features.hpp"
#include "layer_role.hpp"
#include "pnext_chain.hpp"
#include "present_diagnostics.hpp"
#include "swapchain/anti_lag_frame_limit.hpp"
#include "swapchain/create_policy.hpp"
#include "swapchain/low_latency.hpp"
#include "swapchain/past_presentation_ids.hpp"
#include "swapchain/present_layout.hpp"
#include "swapchain/present_marker.hpp"
#include "swapchain/queue_start_probes.hpp"
#include "swapchain/reflex_out_of_band.hpp"
#include "swapchain/release_gate.hpp"
#include "swapchain/retirement.hpp"
#include "swapchain/submit_tag_tracker.hpp"

#include <algorithm>
#include <array>
#include <dlfcn.h>
#include <iostream>
#include <link.h>
#include <span>
#include <string_view>
#include <type_traits>
#include <vulkan/vk_layer.h>

namespace fgvk::layer::entry {
    LayerInfo* layer_info{};
    InstanceInfo* instance_info{};

    // create instance
    VkResult myvkCreateInstance(
            const VkInstanceCreateInfo* info,
            const VkAllocationCallbacks* alloc,
            VkInstance* instance) {
        // apply layer chaining
        auto* layerInfo = reinterpret_cast<VkLayerInstanceCreateInfo*>(const_cast<void*>(info->pNext));
        while (layerInfo && (layerInfo->sType != VK_STRUCTURE_TYPE_LOADER_INSTANCE_CREATE_INFO
                || layerInfo->function != VK_LAYER_LINK_INFO)) {
            layerInfo = reinterpret_cast<VkLayerInstanceCreateInfo*>(const_cast<void*>(layerInfo->pNext));
        }
        if (!layerInfo) {
            std::cerr << "framegen-vulkan: no layer info found in pNext chain, "
                "the previous layer does not follow spec\n";
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        auto* linkInfo = layerInfo->u.pLayerInfo;
        if (!linkInfo) {
            std::cerr << "framegen-vulkan: link info is null, "
                "the previous layer does not follow spec\n";
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        layer_info->GetInstanceProcAddr = linkInfo->pfnNextGetInstanceProcAddr;
        if (!layer_info->GetInstanceProcAddr) {
            std::cerr << "framegen-vulkan: next layer's vkGetInstanceProcAddr is null, "
                "the previous layer does not follow spec\n";
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        layerInfo->u.pLayerInfo = linkInfo->pNext; // advance for next layer

        // create instance
        auto* vkCreateInstance = reinterpret_cast<PFN_vkCreateInstance>(
            layer_info->GetInstanceProcAddr(VK_NULL_HANDLE, "vkCreateInstance"));
        if (!vkCreateInstance) {
            std::cerr << "framegen-vulkan: failed to get next layer's vkCreateInstance, "
                "the previous layer does not follow spec\n";
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        bool lowerInstanceCreated = false;
        const auto rollbackCreatedInstance = [&]() noexcept {
            if (!lowerInstanceCreated || !instance || *instance == VK_NULL_HANDLE)
                return;

            auto* vkDestroyInstance = reinterpret_cast<PFN_vkDestroyInstance>(
                layer_info->GetInstanceProcAddr(*instance, "vkDestroyInstance"));
            if (vkDestroyInstance) {
                vkDestroyInstance(*instance, alloc);
                *instance = VK_NULL_HANDLE;
            } else {
                std::cerr << "framegen-vulkan: failed to roll back a lower Vulkan instance "
                             "after layer initialization failed\n";
            }
            lowerInstanceCreated = false;
        };
        const auto releaseIdleLayerState = []() noexcept {
            if (instance_info)
                return;
            delete layer_info; // NOLINT (memory management)
            layer_info = nullptr;
        };

        try {
            const bool retirementRequested = presentationRetirementRequired(
                layer_info->root.frameGenerationInteropProvisioned());
            InstanceExtensionQuery extensionQuery;
            if (retirementRequested) {
                // Global enumeration is a loader entrypoint: a lower layer's
                // vkGetInstanceProcAddr(NULL, ...) may return a pointer that is
                // unsafe to call (Mesa device_select dereferences missing
                // instance state and crashes), so always ask the loader.
                extensionQuery = queryPresentationInstanceExtensions(
                    nullptr, vk::enumerateLoaderInstanceExtensionProperties);
            }
            const auto& available = extensionQuery.properties;
            VkInstanceCreateInfo newInfo = *info;
            std::vector<const char*> extensions;
            if (info->enabledExtensionCount)
                extensions.assign(info->ppEnabledExtensionNames,
                    info->ppEnabledExtensionNames + info->enabledExtensionCount);
            const auto appendExtension = [&](const char* name) {
                if (!std::ranges::any_of(extensions, [name](const char* existing) {
                        return std::strcmp(existing, name) == 0;
                    }))
                    extensions.push_back(name);
            };
            const auto maintenance1 = surfaceMaintenance1Support(available);
            const bool timingCapabilities = retirementRequested &&
                std::ranges::any_of(available, [](const auto& extension) {
                    return std::string_view(extension.extensionName) == "VK_KHR_get_surface_capabilities2";
                });
            if (timingCapabilities) {
                appendExtension("VK_KHR_surface");
                appendExtension("VK_KHR_get_surface_capabilities2");
            }
            if (retirementRequested) {
                if (maintenance1.khr || maintenance1.ext) {
                    appendExtension("VK_KHR_surface");
                    appendExtension("VK_KHR_get_surface_capabilities2");
                    if (maintenance1.khr)
                        appendExtension(khrSurfaceMaintenance1ExtensionName);
                    if (maintenance1.ext)
                        appendExtension(extSurfaceMaintenance1ExtensionName);
                }
            }
            newInfo.ppEnabledExtensionNames = extensions.data();
            newInfo.enabledExtensionCount = static_cast<uint32_t>(extensions.size());
            layer_info->root.modifyInstanceCreateInfo(newInfo,
                [&, newInfo = &newInfo]() {
                    auto res = vkCreateInstance(newInfo, alloc, instance);
                    present_diagnostics::traceVulkanSetup(layerRoleName, *info, *newInfo,
                        res, res == VK_SUCCESS ? *instance : VK_NULL_HANDLE);
                    if (res != VK_SUCCESS)
                        throw ls::vulkan_error(res, "vkCreateInstance() failed");
                    lowerInstanceCreated = true;
                }
            );

            if (!instance_info)
                instance_info = new InstanceInfo{ // NOLINT (memory management)
                    .funcs = vk::initVulkanInstanceFuncs(*instance,
                        layer_info->GetInstanceProcAddr, true),
                    .surfaceMaintenance1 = maintenance1,
                    .surfaceCapabilities2 = timingCapabilities,
                };
            else {
                // Shared dispatch may serve several Wine instances. Only use
                // a spelling whose prerequisites were enabled on every one.
                instance_info->surfaceMaintenance1.khr &= maintenance1.khr;
                instance_info->surfaceMaintenance1.ext &= maintenance1.ext;
                instance_info->surfaceCapabilities2 &= timingCapabilities;
            }

            {
                const auto query = reinterpret_cast<PFN_vkGetPhysicalDeviceSurfaceCapabilities2KHR>(
                    layer_info->GetInstanceProcAddr(*instance, "vkGetPhysicalDeviceSurfaceCapabilities2KHR"));
                const std::lock_guard lock(instance_info->apiLock);
                auto& handles = instance_info->handles;
                handles.reserve(handles.size() + 1);
                const uint32_t api = info->pApplicationInfo ? info->pApplicationInfo->apiVersion : 0;
                const auto* engine = info->pApplicationInfo ? info->pApplicationInfo->pEngineName : nullptr;
                instance_info->apis.emplace(*instance, InstanceInfo::InstanceApi{
                    *instance, api, engine && std::string_view(engine) == "DXVK", query});
                handles.push_back(*instance);
            }
            lowerInstanceCreated = false;

            return VK_SUCCESS;
        } catch (const ls::vulkan_error& e) {
            rollbackCreatedInstance();
            releaseIdleLayerState();
            if (e.error() == VK_ERROR_EXTENSION_NOT_PRESENT)
                std::cerr << "framegen-vulkan: required Vulkan instance extensions are not present. "
                    "Your GPU driver is not supported.\n";
            return e.error();
        } catch (const std::exception& e) {
            rollbackCreatedInstance();
            releaseIdleLayerState();
            std::cerr << "framegen-vulkan: instance initialization failed:\n";
            std::cerr << "- " << e.what() << '\n';
            return VK_ERROR_INITIALIZATION_FAILED;
        }
    }

    void myvkGetPhysicalDeviceFeatures2(
            VkPhysicalDevice physicalDevice, VkPhysicalDeviceFeatures2* features) {
        // initVulkanInstanceFuncs resolves the core spelling with the KHR
        // alias as fallback. GPA below only exposes supported entrypoints.
        instance_info->funcs.GetPhysicalDeviceFeatures2(physicalDevice, features);
    }

    template<typename Properties>
    void VKAPI_CALL queryQueueFamilies(VkPhysicalDevice physical, uint32_t* count, Properties* families) {
        const auto& lower = instance_info->funcs;
        if constexpr (std::is_same_v<Properties, VkQueueFamilyProperties>)
            lower.GetPhysicalDeviceQueueFamilyProperties(physical, count, families);
        else
            lower.GetPhysicalDeviceQueueFamilyProperties2(physical, count, families);
        if (!families || !*count || !lower.GetPhysicalDeviceProperties2) return;
        VkPhysicalDeviceProperties2 props{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2};
        lower.GetPhysicalDeviceProperties2(physical, &props);
        reserveAmdOutputQueue(props.properties.vendorID, *count, families);
    }

    // Lower pointers cached per thread, so an unarmed application submit
    // or wait costs thread-local loads instead of a map lookup and GDPA.
    // Device destruction invalidates every cache: handles can be reused.
    std::atomic<uint64_t> deviceDispatchEpoch{0};

    template<typename Function, typename Handle>
    struct CachedLower {
        Handle handle{};
        uint64_t epoch{UINT64_MAX};
        Function function{};
        template<typename Resolve>
        Function get(const Handle current, Resolve&& resolve) {
            const auto now = deviceDispatchEpoch.load(std::memory_order_acquire);
            if (current != handle || epoch != now || !function) {
                function = reinterpret_cast<Function>(resolve());
                handle = current;
                epoch = now;
            }
            return function;
        }
    };

    PFN_vkVoidFunction lowerQueueCommand(const VkQueue queue, const char* name) {
        const auto identity = instance_info->queueIdentities.find(queue);
        if (identity == instance_info->queueIdentities.end())
            return layer_info->GetInstanceProcAddr(instance_info->handles.front(), name);
        return instance_info->funcs.GetDeviceProcAddr(identity->second.device, name);
    }

    // Each game submit's frame tag, observed with the pacing profile only. A change of a queue's tag is
    // recorded. Nothing here changes the submit.
    void observeSubmitTags(const VkQueue queue, const uint32_t submitCount, const VkSubmitInfo2* submits) {
        static SubmitTagTracker tracker;
        for (uint32_t index = 0; submits && index < submitCount; ++index) {
            const uint64_t presentId = submissionPresentId(submits[index].pNext);
            if (const auto transition = tracker.observe(queue, presentId))
                present_diagnostics::recordSubmitTag(queue, presentId, *transition);
        }
    }

    // The probe's view of an application queue (swapchain/queue_start_probes.hpp).
    queue_start::QueueSource queueStartSource(const VkQueue queue) {
        const auto identity = instance_info->queueIdentities.find(queue);
        if (identity == instance_info->queueIdentities.end()) return {};
        const auto device = identity->second.device;
        const auto wrapper = instance_info->devices.find(device);
        if (wrapper == instance_info->devices.end()) return {.device = device};
        return {.device = device, .vk = &wrapper->second, .family = identity->second.familyIndex,
            .calibration = instance_info->copyCalibrationDevices.contains(device)};
    }

    // See swapchain/release_gate.hpp: record the cap deadline against the
    // signal-only submit that follows an application present.
    template<const char* Name>
    VkResult VKAPI_CALL myvkQueueSubmit2CommonBody(VkQueue queue, uint32_t submitCount,
            const VkSubmitInfo2* submits, VkFence fence);
    template<const char* Name>
    VkResult VKAPI_CALL myvkQueueSubmit2Common(VkQueue queue, uint32_t submitCount,
            const VkSubmitInfo2* submits, VkFence fence) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::QueueSubmit2);
        return span.returned(myvkQueueSubmit2CommonBody<Name>(queue, submitCount, submits, fence));
    }
    template<const char* Name>
    VkResult VKAPI_CALL myvkQueueSubmit2CommonBody(VkQueue queue, uint32_t submitCount,
            const VkSubmitInfo2* submits, VkFence fence) {
        static thread_local CachedLower<PFN_vkQueueSubmit2, VkQueue> lower;
        const auto next = lower.get(queue, [&] { return lowerQueueCommand(queue, Name); });
        ReleaseGate::global().observeSubmit2(queue, submitCount, submits, fence);
        if (!present_diagnostics::pacingProfileEnabled()) return next(queue, submitCount, submits, fence);
        observeSubmitTags(queue, submitCount, submits);
        // The game's own submits carry the frame's start and end timestamps; fgvk's submits call the lower
        // function directly and are untouched. vkQueueSubmit (v1) is not probed: VKD3D-Proton submits with
        // vkQueueSubmit2. Cost with the pacing profile only: at most two extra command buffers per call.
        const auto probed = submits ? queue_start::prepare(queue, std::span{submits, submitCount}, queueStartSource)
                                    : std::span<const VkSubmitInfo2>{};
        if (probed.data() == submits) return next(queue, submitCount, submits, fence);
        return next(queue, static_cast<uint32_t>(probed.size()), probed.data(), fence);
    }
    constexpr char queueSubmit2Name[] = "vkQueueSubmit2";
    constexpr char queueSubmit2KhrName[] = "vkQueueSubmit2KHR";

    thread_local ReflexSleepWait pendingReflexSleep;

    // Delay a successful application wait on a recorded release token until
    // its cap deadline. A deadline after the caller's timeout keeps the token
    // and reports VK_TIMEOUT, as if the value had not yet been reached.
    template<const char* Name>
    VkResult VKAPI_CALL myvkWaitSemaphoresCommonBody(VkDevice device,
            const VkSemaphoreWaitInfo* info, uint64_t timeout);
    template<const char* Name>
    VkResult VKAPI_CALL myvkWaitSemaphoresCommon(VkDevice device,
            const VkSemaphoreWaitInfo* info, uint64_t timeout) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::WaitSemaphores);
        if (info) span.semaphoreWait(info->semaphoreCount, timeout);
        const auto result = myvkWaitSemaphoresCommonBody<Name>(device, info, timeout);
        if (pendingReflexSleep.swapchain) {
            const auto key = pendingReflexSleep.take(device, info, timeout, result);
            if (key) {
                if (const auto attribution = ReflexPresentAttributionRegistry::find(key))
                    span.reflexBacklog(attribution->backlog.recover(pendingReflexSleep.started));
            }
        }
        return span.returned(result);
    }
    template<const char* Name>
    VkResult VKAPI_CALL myvkWaitSemaphoresCommonBody(VkDevice device,
            const VkSemaphoreWaitInfo* info, uint64_t timeout) {
        static thread_local CachedLower<PFN_vkWaitSemaphores, VkDevice> lower;
        const auto next = lower.get(device, [&] {
            return instance_info->funcs.GetDeviceProcAddr(device, Name); });
        auto& gate = ReleaseGate::global();
        if (gate.empty() || !info) return next(device, info, timeout);
        using Clock = ReleaseGate::Clock;
        const auto started = Clock::now();
        const auto result = next(device, info, timeout);
        if (result != VK_SUCCESS) return result;
        const auto now = Clock::now();
        const auto limit = timeout >= uint64_t{3'600'000'000'000}
            ? Clock::time_point::max() : started + std::chrono::nanoseconds(timeout);
        const auto release = gate.released(*info, now, limit);
        if (!release) return result;
        std::this_thread::sleep_until(release->consumed ? release->deadline : limit);
        if (release->consumed) {
            // Hold while the worker is behind schedule for a free lower image.
            const auto held = ReleaseGate::waitForFifo(*release, limit);
            if (held > Clock::duration::zero() && release->owner)
                release->owner->fifoHoldNs.fetch_add(
                    static_cast<uint64_t>(std::chrono::duration_cast<std::chrono::nanoseconds>(held).count()),
                    std::memory_order_relaxed);
        }
        if (release->consumed) ReleaseGate::noteReturned(*release, Clock::now());
        return release->consumed ? VK_SUCCESS : VK_TIMEOUT;
    }
    constexpr char waitSemaphoresName[] = "vkWaitSemaphores";
    constexpr char waitSemaphoresKhrName[] = "vkWaitSemaphoresKHR";

    // A successful application wait on a present ID is held to the deadline of the
    // present's release token, as the semaphore wait above is (see release_gate.hpp).
    // The sleep is on the waiting thread. A deadline past the caller's timeout keeps the
    // token and reports VK_TIMEOUT.
    VkResult holdPresentRelease(const VkSwapchainKHR swapchain, const uint64_t presentId,
            const uint64_t timeout, const ReleaseGate::Clock::time_point started, const VkResult result) {
        if (result != VK_SUCCESS && result != VK_SUBOPTIMAL_KHR) return result;
        auto& gate = ReleaseGate::global();
        if (gate.empty()) return result;
        using Clock = ReleaseGate::Clock;
        const auto now = Clock::now();
        const auto limit = timeout >= uint64_t{3'600'000'000'000}
            ? Clock::time_point::max() : started + std::chrono::nanoseconds(timeout);
        const auto release = gate.releasedPresent(swapchain, presentId, now, limit);
        if (!release) return result;
        std::this_thread::sleep_until(release->consumed ? release->deadline : limit);
        if (release->consumed) {
            // Hold while the worker is behind schedule for a free lower image.
            const auto held = ReleaseGate::waitForFifo(*release, limit);
            if (held > Clock::duration::zero() && release->owner)
                release->owner->fifoHoldNs.fetch_add(
                    static_cast<uint64_t>(std::chrono::duration_cast<std::chrono::nanoseconds>(held).count()),
                    std::memory_order_relaxed);
        }
        if (release->consumed) ReleaseGate::noteReturned(*release, Clock::now());
        return release->consumed ? result : VK_TIMEOUT;
    }

    bool isOptionalReleaseCommand(const std::string_view name) {
        return name == queueSubmit2Name || name == queueSubmit2KhrName ||
            name == waitSemaphoresName || name == waitSemaphoresKhrName;
    }

    // Exported only where the lower instance exports it, like the features2 query: an
    // unmatched process gets the lower pointer, and a matched one gets the logging wrapper.
    bool isOptionalSurfaceFormatCommand(const std::string_view name) {
        return name == "vkGetPhysicalDeviceSurfaceFormatsKHR" ||
            name == "vkGetPhysicalDeviceSurfaceFormats2KHR";
    }

    // Layer-owned swapchain images intercept these only when the lower
    // device exposes the matching release command.
    bool isOptionalSwapchainReleaseCommand(const std::string_view name) {
        return name == "vkReleaseSwapchainImagesKHR" ||
            name == "vkReleaseSwapchainImagesEXT";
    }

    // destroy instance
    void myvkDestroyInstance(VkInstance instance, const VkAllocationCallbacks* alloc) {
        {
            const std::lock_guard lock(instance_info->apiLock);
            instance_info->apis.erase(instance);
        }
        // remove instance handle
        auto it = std::ranges::find(instance_info->handles, instance);
        if (it != instance_info->handles.end())
            instance_info->handles.erase(it);

        const bool lastInstance = instance_info->handles.empty();

        // destroy instance
        auto vkDestroyInstance = reinterpret_cast<PFN_vkDestroyInstance>(
            layer_info->GetInstanceProcAddr(instance, "vkDestroyInstance"));
        if (!vkDestroyInstance) {
            std::cerr << "framegen-vulkan: failed to get next layer's vkDestroyInstance, "
                "the previous layer does not follow spec\n";

            if (lastInstance) {
                delete instance_info; // NOLINT (memory management)
                instance_info = nullptr;
                delete layer_info; // NOLINT (memory management)
                layer_info = nullptr;
            }
            return;
        }

        vkDestroyInstance(instance, alloc);

        // The Vulkan loader may unload this shared object as soon as the final
        // vkDestroyInstance() wrapper returns. Root and its deferred-present
        // workers own threads, so leaving the process-global LayerInfo allocated
        // lets those workers resume inside unmapped layer code after dlclose().
        // Destroy all layer-owned state, including joining the monitor, while
        // our code is still resident. A later loader negotiation can recreate
        // the state if the application opens another Vulkan instance.
        if (lastInstance) {
            delete instance_info; // NOLINT (memory management)
            instance_info = nullptr;
            delete layer_info; // NOLINT (memory management)
            layer_info = nullptr;
        }
    }

    bool isPresentWaitCommand(const std::string_view name) {
        return name == "vkWaitForPresentKHR"
#if defined(VK_KHR_present_wait2)
            || name == "vkWaitForPresent2KHR"
#endif
            ;
    }

    // The past presentation timing query, exported only where the lower device exports it (VK_EXT_present_timing).
    bool isPresentTimingCommand(const std::string_view name) {
#if defined(VK_EXT_present_timing)
        return name == "vkGetPastPresentationTimingEXT";
#else
        static_cast<void>(name);
        return false;
#endif
    }

    bool isOptionalPresentationCommand(const std::string_view name) {
        return name == "vkAcquireNextImage2KHR" || isPresentWaitCommand(name) || isPresentTimingCommand(name);
    }

    std::shared_ptr<InternalSwapchainImages> internalImagesFor(VkSwapchainKHR swapchain) {
        const auto live = layer_info->root.swapchains.find(swapchain);
        if (!live) return {};
        const std::lock_guard lock(live->imagesMutex);
        return live->images;
    }

    // A swapchain error from a present wait also becomes sticky on the layer's
    // internal images, so an application acquire blocked on them returns it. The
    // result itself is returned unchanged.
    VkResult noteInternalPresentWaitError(const VkSwapchainKHR swapchain, const VkResult result) {
        if (result == VK_ERROR_OUT_OF_DATE_KHR || result == VK_ERROR_SURFACE_LOST_KHR ||
                result == VK_ERROR_FULL_SCREEN_EXCLUSIVE_MODE_LOST_EXT) {
            if (auto internal = internalImagesFor(swapchain))
                internal->noteLowerError(result);
        }
        return result;
    }

    // Removes the observer of `swapchain`, if any, and returns it. The caller's copy is destroyed after this
    // returns, so an observer whose last owner this is (and whose reader it joins) dies outside the mutex.
    std::shared_ptr<WaylandPresentationFeedback> takePresentWaitObserver(const VkSwapchainKHR swapchain) {
        const std::lock_guard lock(instance_info->presentWaitObserversMutex);
        const auto found = instance_info->presentWaitObservers.find(swapchain);
        if (found == instance_info->presentWaitObservers.end()) return {};
        auto taken = std::move(found->second);
        instance_info->presentWaitObservers.erase(found);
        return taken;
    }

    // Completes a present wait from the compositor's presented/discarded feedback for that present or a later
    // one, and calls the driver's wait otherwise. The observer is copied under its mutex, and the driver is called
    // with no lock held. While the feedback runs, the driver is polled with a zero timeout every 2 ms, which bounds
    // how long a wait can lag the feedback; once the reader stops, the driver takes the budget that is left.
    template<typename Next>
    VkResult waitWithCompositorFeedback(const VkSwapchainKHR swapchain, const uint64_t lowerId,
            const uint64_t remaining, Next&& next) {
        std::shared_ptr<WaylandPresentationFeedback> observer;
        {
            const std::lock_guard lock(instance_info->presentWaitObserversMutex);
            if (const auto found = instance_info->presentWaitObservers.find(swapchain);
                    found != instance_info->presentWaitObservers.end())
                observer = found->second;
        }
        if (dma::active(swapchain)) {
            if (!observer || !observer->readerRunning() || !lowerId) return VK_ERROR_OUT_OF_DATE_KHR;
            const auto duration = std::chrono::nanoseconds(std::min<uint64_t>(remaining, 2000000000ULL));
            if (observer->waitSettled(swapchain, lowerId, duration)) return VK_SUCCESS;
            return remaining > 2000000000ULL ? VK_ERROR_OUT_OF_DATE_KHR : VK_TIMEOUT;
        }
        // A zero lower ID names no present, so the driver answers for it.
        if (!observer || lowerId == 0 || !observer->readerRunning()) return next(lowerId, remaining);
        using Nanos = std::chrono::nanoseconds;
        using Clock = std::chrono::steady_clock;
        const auto start = Clock::now();
        const Nanos budget = remaining == UINT64_MAX ? Nanos::max()
            : Nanos(static_cast<int64_t>(std::min<uint64_t>(remaining, INT64_MAX)));
        const Nanos pollInterval = std::chrono::milliseconds(2);
        for (;;) {
            if (observer->waitSettled(swapchain, lowerId, Nanos::zero())) return VK_SUCCESS;
            if (!observer->readerRunning()) {
                const auto elapsed = std::chrono::duration_cast<Nanos>(Clock::now() - start);
                const Nanos left = budget > elapsed ? budget - elapsed : Nanos::zero();
                return next(lowerId, remaining == UINT64_MAX ? UINT64_MAX : static_cast<uint64_t>(left.count()));
            }
            const VkResult result = next(lowerId, 0);
            if (result != VK_TIMEOUT) return result;
            const auto elapsed = std::chrono::duration_cast<Nanos>(Clock::now() - start);
            if (remaining != UINT64_MAX && elapsed >= budget) return VK_TIMEOUT;
            const Nanos slice = std::min(pollInterval, budget - elapsed);
            if (observer->waitSettled(swapchain, lowerId, slice)) return VK_SUCCESS;
        }
    }

    // Instrument only an application-invoked wait. Completion comes only from the driver, or from the
    // compositor's presented/discarded feedback for that present or a later one (WR2). Do not shorten
    // timeouts, reinterpret present IDs, or take a swapchain-owner lock across the driver's blocking call.
    // GPA gates retain optional support.
    VkResult VKAPI_CALL myvkWaitForPresentKHRBody(VkDevice device,
            VkSwapchainKHR swapchain, uint64_t presentId, uint64_t timeout);
    VkResult VKAPI_CALL myvkWaitForPresentKHR(VkDevice device,
            VkSwapchainKHR swapchain, uint64_t presentId, uint64_t timeout) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::WaitForPresent);
        span.presentWait(presentId, timeout);
        return span.returned(myvkWaitForPresentKHRBody(device, swapchain, presentId, timeout));
    }
    VkResult VKAPI_CALL myvkWaitForPresentKHRBody(VkDevice device,
            VkSwapchainKHR swapchain, uint64_t presentId, uint64_t timeout) {
        const auto next = reinterpret_cast<PFN_vkWaitForPresentKHR>(
            instance_info->funcs.GetDeviceProcAddr(device, "vkWaitForPresentKHR"));
        return present_diagnostics::observeApplicationPresentWait(device, swapchain,
            present_diagnostics::PresentWaitApi::Khr, presentId, timeout,
            [&] {
                const auto started = ReleaseGate::Clock::now();
                // The lower ID (the application's own ID outside the on-screen gate).
                const auto result = DeferredPresent::waitForPresent(device, swapchain, presentId, timeout,
                    [&](uint64_t lowerId, uint64_t remaining) {
                        // See waitWithCompositorFeedback.
                        return waitWithCompositorFeedback(swapchain, lowerId, remaining,
                            [&](uint64_t id, uint64_t wait) { return next(device, swapchain, id, wait); });
                    });
                return noteInternalPresentWaitError(swapchain,
                    holdPresentRelease(swapchain, presentId, timeout, started, result));
            });
    }

#if defined(VK_KHR_present_wait2)
    VkResult VKAPI_CALL myvkWaitForPresent2KHRBody(VkDevice device,
            VkSwapchainKHR swapchain, const VkPresentWait2InfoKHR* info);
    VkResult VKAPI_CALL myvkWaitForPresent2KHR(VkDevice device,
            VkSwapchainKHR swapchain, const VkPresentWait2InfoKHR* info) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::WaitForPresent2);
        if (info) span.presentWait(info->presentId, info->timeout);
        return span.returned(myvkWaitForPresent2KHRBody(device, swapchain, info));
    }
    VkResult VKAPI_CALL myvkWaitForPresent2KHRBody(VkDevice device,
            VkSwapchainKHR swapchain, const VkPresentWait2InfoKHR* info) {
        const auto next = reinterpret_cast<PFN_vkWaitForPresent2KHR>(
            instance_info->funcs.GetDeviceProcAddr(device, "vkWaitForPresent2KHR"));
        return present_diagnostics::observeApplicationPresentWait(device, swapchain,
            present_diagnostics::PresentWaitApi::Khr2, info->presentId, info->timeout,
            [&] {
                const auto started = ReleaseGate::Clock::now();
                const auto result = DeferredPresent::waitForPresent(device, swapchain, info->presentId, info->timeout,
                    [&](uint64_t lowerId, uint64_t remaining) {
                        // See waitWithCompositorFeedback. The lower ID is the one GP1 names below.
                        return waitWithCompositorFeedback(swapchain, lowerId, remaining,
                            [&](uint64_t id, uint64_t wait) {
                                // The lower ID (the application's own ID outside the on-screen gate).
                                auto adjusted = *info;
                                adjusted.presentId = id;
                                adjusted.timeout = wait;
                                return next(device, swapchain, &adjusted);
                            });
                    });
                return noteInternalPresentWaitError(swapchain,
                    holdPresentRelease(swapchain, info->presentId, info->timeout, started, result));
            });
    }
#endif

    // get optional function pointer override
    PFN_vkVoidFunction getProcAddr(const std::string& name) {
        // The application role also joins its present waits for completion pacing
        // when diagnostics are off.
        auto it = layer_info->map.find(name);
        if (it == layer_info->map.end()) return nullptr;

        if (layer_info->root.active()) return it->second;

        // A dormant layer still owns its instance/device lifecycle wrappers,
        // which establish the next-layer pointers and release process state.
        // Swapchain and present entrypoints must bypass framegen-vulkan completely because
        // an unmatched application did not enable framegen-vulkan's required extensions.
        if (name == "vkCreateInstance" || name == "vkDestroyInstance"
                || name == "vkCreateDevice" || name == "vkDestroyDevice")
            return it->second;

        return nullptr;
    }

    // get instance-level function pointers
    PFN_vkVoidFunction myvkGetInstanceProcAddr(VkInstance instance, const char* name) {
        if (!name) return nullptr;
        // A loader may cache the negotiated GPA function across multiple
        // VkInstance lifetimes without negotiating again. The final instance
        // teardown destroys Root so its monitor thread is joined before a
        // possible dlclose; recreate that process state on the next GPA query.
        if (!layer_info && !initializeLayerInfo()) return nullptr;

        if (std::string_view(name) == "vkGetPhysicalDeviceFeatures2" ||
                std::string_view(name) == "vkGetPhysicalDeviceFeatures2KHR" ||
#if defined(FGVK_WAYLAND_DMABUF) && defined(VK_EXT_present_timing)
                std::string_view(name) == "vkGetPhysicalDeviceSurfaceCapabilities2KHR" ||
#endif
                isOptionalSurfaceFormatCommand(name) ||
                isOptionalPresentationCommand(name) || isOptionalReleaseCommand(name) ||
                isOptionalSwapchainReleaseCommand(name)) {
            if (!instance || !layer_info->GetInstanceProcAddr ||
                    !layer_info->GetInstanceProcAddr(instance, name)) {
                return nullptr;
            }
        }

        auto func = getProcAddr(name);
        if (func) return func;

        if (!layer_info->GetInstanceProcAddr) return nullptr;
        const auto lower = layer_info->GetInstanceProcAddr(instance, name);
        if (lower && instance && instance_info && layer_info->reserveAmdCompute) {
            if (std::string_view(name) == "vkGetPhysicalDeviceQueueFamilyProperties")
                return reinterpret_cast<PFN_vkVoidFunction>(queryQueueFamilies<VkQueueFamilyProperties>);
            if (instance_info->funcs.GetPhysicalDeviceQueueFamilyProperties2 &&
                    (std::string_view(name) == "vkGetPhysicalDeviceQueueFamilyProperties2" ||
                     std::string_view(name) == "vkGetPhysicalDeviceQueueFamilyProperties2KHR"))
                return reinterpret_cast<PFN_vkVoidFunction>(queryQueueFamilies<VkQueueFamilyProperties2>);
        }
        if (lower && instance && layer_info->root.frameGenerationInteropProvisioned()) {
            if (auto override = present_layout::command(name)) return override;
        }
        return lower;
    }

    // get device-level function pointers
    // Reflex wrappers. A request on a framegen-vulkan swapchain is remembered and forwarded with the
    // frame limit applied (reflex_frame_limit.hpp); any other request is forwarded unchanged. The
    // extension is never advertised; these answer only an app that asks for it.
    VkResult VKAPI_CALL myvkSetLatencySleepModeNV(VkDevice device, VkSwapchainKHR swapchain,
            const VkLatencySleepModeInfoNV* info) {
        static thread_local CachedLower<PFN_vkSetLatencySleepModeNV, VkDevice> lower;
        const auto next = lower.get(device, [&] {
            return instance_info->funcs.GetDeviceProcAddr(device, "vkSetLatencySleepModeNV"); });
        if (!next) return VK_ERROR_EXTENSION_NOT_PRESENT;
        const auto limit = ReflexFrameLimitRegistry::get(swapchain);
        const auto result = info
            ? limit->applicationRequest(swapchain, *info, [&](const ReflexFrameLimit::Forward& forward) {
                return next(device, swapchain, &forward.info);
            })
            : limit->clearRequest([&] { return next(device, swapchain, nullptr); });
        if (result == VK_SUCCESS && (!info || !info->lowLatencyMode)) {
            if (const auto attribution = ReflexPresentAttributionRegistry::find(swapchain))
                attribution->backlog.enable(false);
        }
        present_diagnostics::recordReflexMode(info ? info->lowLatencyMode : VK_FALSE,
            info ? info->lowLatencyBoost : VK_FALSE, info ? info->minimumIntervalUs : 0, result);
        return result;
    }

    // Driver Reflex frame reports of a managed swapchain, read with the pacing profile on. Every 16th sleep makes two
    // vkGetLatencyTimingsNV calls (the count, then up to 64 reports); each report with a new present ID is recorded.
    // Nothing here changes the sleep's result, and no other path calls it.
    void recordReflexTimings(const VkDevice device, const VkSwapchainKHR swapchain) {
        if (!present_diagnostics::pacingProfileEnabled()) return;
        const auto attribution = ReflexPresentAttributionRegistry::find(swapchain);
        if (!attribution || !attribution->timing().due()) return;
        static thread_local CachedLower<PFN_vkGetLatencyTimingsNV, VkDevice> lower;
        const auto query = lower.get(device, [&] {
            return instance_info->funcs.GetDeviceProcAddr(device, "vkGetLatencyTimingsNV"); });
        if (!query) return;
        constexpr uint32_t capacity = 64;
        const auto started = present_diagnostics::Clock::now();
        VkGetLatencyMarkerInfoNV info{
            .sType = VK_STRUCTURE_TYPE_GET_LATENCY_MARKER_INFO_NV, .pNext = nullptr,
            .timingCount = 0, .pTimings = nullptr,
        };
        query(device, swapchain, &info);
        std::array<VkLatencyTimingsFrameReportNV, capacity> reports{};
        for (auto& report : reports) report.sType = VK_STRUCTURE_TYPE_LATENCY_TIMINGS_FRAME_REPORT_NV;
        info.timingCount = std::min(info.timingCount, capacity);
        info.pTimings = reports.data();
        query(device, swapchain, &info);
        const auto queryNs = std::chrono::duration_cast<std::chrono::nanoseconds>(
            present_diagnostics::Clock::now() - started).count();
        const auto returned = std::min(info.timingCount, capacity);
        for (uint32_t index = 0; index < returned; ++index) {
            const auto& report = reports[index];
            if (report.presentID != 0 && attribution->timing().fresh(report.presentID))
                present_diagnostics::recordReflexTiming(report, queryNs);
        }
    }

    VkResult VKAPI_CALL myvkLatencySleepNV(VkDevice device, VkSwapchainKHR swapchain,
            const VkLatencySleepInfoNV* info) {
        static thread_local CachedLower<PFN_vkLatencySleepNV, VkDevice> lower;
        const auto next = lower.get(device, [&] {
            return instance_info->funcs.GetDeviceProcAddr(device, "vkLatencySleepNV"); });
        if (!next) return VK_ERROR_EXTENSION_NOT_PRESENT;
        const auto entered = present_diagnostics::Clock::now();
        const auto result = next(device, swapchain, info);
        pendingReflexSleep = result == VK_SUCCESS && info
            ? ReflexSleepWait{device, swapchain, info->signalSemaphore, info->value, entered}
            : ReflexSleepWait{};
        present_diagnostics::recordReflexSleep(entered, present_diagnostics::Clock::now(), result);
        recordReflexTimings(device, swapchain);
        return result;
    }

    void VKAPI_CALL myvkSetLatencyMarkerNV(VkDevice device, VkSwapchainKHR swapchain,
            const VkSetLatencyMarkerInfoNV* info) {
        static thread_local CachedLower<PFN_vkSetLatencyMarkerNV, VkDevice> lower;
        const auto next = lower.get(device, [&] {
            return instance_info->funcs.GetDeviceProcAddr(device, "vkSetLatencyMarkerNV"); });
        if (!next) return;
        if (info) present_diagnostics::recordReflexMarker(info->presentID, info->marker,
            present_diagnostics::Clock::now(), false, swapchain);
        // A managed swapchain's out-of-band pair is fgvk's own (reflex_present_attribution.hpp).
        if (info) {
            const auto attribution = ReflexPresentAttributionRegistry::find(swapchain);
            if (attribution && !attribution->applicationMarker(info->marker, info->presentID)) return;
        }
        next(device, swapchain, info);
    }

    // The Reflex wrapper for a command the next layer exports. A next layer without the command
    // returns nothing and the lookup stays unchanged. Recording inside the wrappers is still
    // gated by the pacing profile.
    PFN_vkVoidFunction reflexPassThrough(VkDevice device, const char* name) {
        PFN_vkVoidFunction wrapper{};
        if (std::string_view(name) == "vkSetLatencySleepModeNV")
            wrapper = reinterpret_cast<PFN_vkVoidFunction>(myvkSetLatencySleepModeNV);
        else if (std::string_view(name) == "vkLatencySleepNV")
            wrapper = reinterpret_cast<PFN_vkVoidFunction>(myvkLatencySleepNV);
        else if (std::string_view(name) == "vkSetLatencyMarkerNV")
            wrapper = reinterpret_cast<PFN_vkVoidFunction>(myvkSetLatencyMarkerNV);
        if (!wrapper || !instance_info->funcs.GetDeviceProcAddr(device, name)) return nullptr;
        return wrapper;
    }

    // The application's AMD anti-lag update, limited with the frame-generation cap (anti_lag_frame_limit.hpp).
    // A null pData forwards unchanged. The extension is never advertised, and the update is returned only when the
    // next layer exports the command, as the Reflex wrappers are.
    void VKAPI_CALL myvkAntiLagUpdateAMD(VkDevice device, const VkAntiLagDataAMD* pData) {
        static thread_local CachedLower<PFN_vkAntiLagUpdateAMD, VkDevice> lower;
        const auto next = lower.get(device, [&] {
            return instance_info->funcs.GetDeviceProcAddr(device, "vkAntiLagUpdateAMD"); });
        if (!next) return;
        AntiLagFrameLimitRegistry::get(device)->applicationUpdate(pData,
            [&](const VkAntiLagDataAMD* forwarded) {
                next(device, forwarded);
                // vkAntiLagUpdateAMD returns nothing; the call is reported as VK_SUCCESS.
                return VK_SUCCESS;
            });
    }

    PFN_vkVoidFunction antiLagPassThrough(VkDevice device, const char* name) {
        if (std::string_view(name) != "vkAntiLagUpdateAMD") return nullptr;
        if (!instance_info->funcs.GetDeviceProcAddr(device, name)) return nullptr;
        return reinterpret_cast<PFN_vkVoidFunction>(myvkAntiLagUpdateAMD);
    }

#if defined(VK_EXT_present_timing)
    // The application's past presentation timings on a swapchain whose on-screen gate is active. The driver reports the lower
    // IDs; each kept entry gets the application ID it was recorded with, and an entry with none is removed (past_presentation_ids.hpp).
    // The call goes down unchanged first: no gate, a count query, a swapchain without an owner or a failed call return its result
    // untouched. The driver overwrites each presentStageCount, so the application's stage capacities are read before the call.
    VkResult VKAPI_CALL myvkGetPastPresentationTimingEXT(VkDevice device,
            const VkPastPresentationTimingInfoEXT* info, VkPastPresentationTimingPropertiesEXT* properties) {
        static thread_local CachedLower<PFN_vkGetPastPresentationTimingEXT, VkDevice> lower;
        const auto next = lower.get(device, [&] {
            return instance_info->funcs.GetDeviceProcAddr(device, "vkGetPastPresentationTimingEXT"); });
        if (!next) return VK_ERROR_EXTENSION_NOT_PRESENT;
        // With the pacing profile, every entry the driver returns is recorded, gated or not. Without the profile this is one
        // false test, and the call and its result are the same as before.
        const bool recorded = info && properties && properties->pPresentationTimings &&
            present_diagnostics::pacingProfileEnabled();
        std::shared_ptr<OnScreenIds> ids;
        if (info && properties && properties->pPresentationTimings && OnScreenRegistry::anyActive())
            ids = OnScreenRegistry::find({handleBits(device), handleBits(info->swapchain)});
        if (!ids && !recorded) return next(device, info, properties);
        std::vector<uint32_t> capacities;
        if (ids) {
            capacities.resize(properties->presentationTimingCount);
            for (size_t i = 0; i < capacities.size(); ++i) {
                const auto& slot = properties->pPresentationTimings[i];
                capacities[i] = slot.pPresentStages ? slot.presentStageCount : 0;
            }
        }
        const VkResult result = next(device, info, properties);
        if (result != VK_SUCCESS && result != VK_INCOMPLETE) return result;
        // The entries are copied before the rewrite, which compacts the array and moves the stages of each kept entry.
        std::vector<present_diagnostics::PastTimingEntry> entries;
        if (recorded) {
            entries.reserve(properties->presentationTimingCount);
            for (uint32_t i = 0; i < properties->presentationTimingCount; ++i)
                entries.push_back(present_diagnostics::pastTimingEntry(properties->pPresentationTimings[i]));
        }
        if (!ids) {
            // No gate: the driver reports the application's own IDs, so nothing is rewritten or dropped.
            if (recorded) {
                for (auto& entry : entries) entry.appPresentId = entry.lowerPresentId;
                present_diagnostics::logPacingPastTiming(info->swapchain, entries);
            }
            return result;
        }
        std::vector<uint64_t> applicationIds(entries.size());
        const uint32_t removed = rewritePastPresentationIds(*properties, capacities, *ids, applicationIds);
        if (recorded) {
            for (size_t i = 0; i < entries.size(); ++i) {
                entries[i].appPresentId = applicationIds[i];
                entries[i].dropped = applicationIds[i] == 0;
            }
            present_diagnostics::logPacingPastTiming(info->swapchain, entries);
        }
        if (removed && ids->firstDrop())
            std::clog << "framegen-vulkan: past presentation timing: removed " << removed
                      << " entries with no application ID; swapchain=0x" << std::hex << handleBits(info->swapchain)
                      << std::dec << '\n';
        return result;
    }
#endif

    PFN_vkVoidFunction myvkGetDeviceProcAddr(VkDevice device, const char* name) {
        if (!name) return nullptr;
        if (!layer_info || !instance_info) return nullptr;

        if (!instance_info->funcs.GetDeviceProcAddr) return nullptr;

        if ((isOptionalPresentationCommand(name) || isOptionalReleaseCommand(name) ||
                isOptionalSwapchainReleaseCommand(name)) &&
                !instance_info->funcs.GetDeviceProcAddr(device, name))
            return nullptr;

        // A lower VkDevice can outlive a failed optional framegen-vulkan wrapper
        // initialization. Forward every command for that device directly,
        // retaining only our destruction hook so the pass-through registry is
        // cleaned before the driver destroys the handle.
        if (instance_info->nativeDevices.contains(device)) {
            if (std::string(name) == "vkDestroyDevice")
                return reinterpret_cast<PFN_vkVoidFunction>(myvkDestroyDevice);
            return instance_info->funcs.GetDeviceProcAddr(device, name);
        }

        if (const auto reflex = reflexPassThrough(device, name)) return reflex;
        if (const auto antiLag = antiLagPassThrough(device, name)) return antiLag;
        auto func = getProcAddr(name);
        if (func) return func;

        const auto lower = instance_info->funcs.GetDeviceProcAddr(device, name);
        if (lower && layer_info->root.frameGenerationInteropProvisioned()) {
            if (auto override = present_layout::command(name)) return override;
        }
        return lower;
    }
    bool initializeLayerInfo() {
        if (layer_info) return true;

        try {
            layer_info = new LayerInfo { // NOLINT (memory management)
                .map = {
#define VKPTR(name) reinterpret_cast<PFN_vkVoidFunction>(name)
                    { "vkCreateInstance", VKPTR(myvkCreateInstance) },
                    { "vkCreateDevice", VKPTR(myvkCreateDevice) },
                    { "vkGetPhysicalDeviceFeatures2", VKPTR(myvkGetPhysicalDeviceFeatures2) },
                    { "vkGetPhysicalDeviceFeatures2KHR", VKPTR(myvkGetPhysicalDeviceFeatures2) },
                    { "vkDestroyDevice", VKPTR(myvkDestroyDevice) },
                    { "vkDeviceWaitIdle", VKPTR(myvkDeviceWaitIdle) },
                    { "vkQueueWaitIdle", VKPTR(myvkQueueWaitIdle) },
                    { queueSubmit2Name, VKPTR(myvkQueueSubmit2Common<queueSubmit2Name>) },
                    { queueSubmit2KhrName, VKPTR(myvkQueueSubmit2Common<queueSubmit2KhrName>) },
                    { waitSemaphoresName, VKPTR(myvkWaitSemaphoresCommon<waitSemaphoresName>) },
                    { waitSemaphoresKhrName, VKPTR(myvkWaitSemaphoresCommon<waitSemaphoresKhrName>) },
                    { "vkDestroyInstance", VKPTR(myvkDestroyInstance) },
                    { "vkCreateWaylandSurfaceKHR",
                        VKPTR(myvkCreateWaylandSurfaceKHR) },
                    { "vkCreateXcbSurfaceKHR",
                        VKPTR(myvkCreateXcbSurfaceKHR) },
                    { "vkCreateXlibSurfaceKHR",
                        VKPTR(myvkCreateXlibSurfaceKHR) },
                    { "vkDestroySurfaceKHR", VKPTR(myvkDestroySurfaceKHR) },
#if defined(FGVK_WAYLAND_DMABUF) && defined(VK_EXT_present_timing)
                    { "vkGetPhysicalDeviceSurfaceCapabilities2KHR", VKPTR(myvkGetPhysicalDeviceSurfaceCapabilities2KHR) },
#endif
                    { "vkGetPhysicalDeviceSurfaceFormatsKHR", VKPTR(myvkGetPhysicalDeviceSurfaceFormatsKHR) },
                    { "vkGetPhysicalDeviceSurfaceFormats2KHR", VKPTR(myvkGetPhysicalDeviceSurfaceFormats2KHR) },
                    { "vkCreateSwapchainKHR", VKPTR(myvkCreateSwapchainKHR) },
                    { "vkAcquireNextImageKHR", VKPTR(myvkAcquireNextImageKHR) },
                    { "vkAcquireNextImage2KHR", VKPTR(myvkAcquireNextImage2KHR) },
                    { "vkGetSwapchainImagesKHR", VKPTR(myvkGetSwapchainImagesKHR) },
#if defined(VK_KHR_swapchain_maintenance1)
                    { "vkReleaseSwapchainImagesKHR", VKPTR(myvkReleaseSwapchainImagesKHR) },
#endif
#if defined(VK_EXT_swapchain_maintenance1)
                    { "vkReleaseSwapchainImagesEXT", VKPTR(myvkReleaseSwapchainImagesEXT) },
#endif
                    { "vkQueuePresentKHR", VKPTR(myvkQueuePresentKHR) },
                    { "vkWaitForPresentKHR", VKPTR(myvkWaitForPresentKHR) },
#if defined(VK_KHR_present_wait2)
                    { "vkWaitForPresent2KHR", VKPTR(myvkWaitForPresent2KHR) },
#endif
#if defined(VK_EXT_present_timing)
                    { "vkGetPastPresentationTimingEXT", VKPTR(myvkGetPastPresentationTimingEXT) },
#endif
                    { "vkDestroySwapchainKHR", VKPTR(myvkDestroySwapchainKHR) }
#undef VKPTR
                },
                .root = Root()
            };

        } catch (const std::exception& e) {
            std::cerr << "framegen-vulkan: layer initialization failed:\n";
            std::cerr << "- " << e.what() << '\n';
            return false;
        }

        return true;
    }
}

using namespace fgvk::layer::entry;

// Interface-version negotiation is the modern layer ABI. Keep the traditional
// proc-address exports as a compatibility path for older loaders.
__attribute__((visibility("default")))
VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL vkGetInstanceProcAddr(
        VkInstance instance, const char* name) {
    return myvkGetInstanceProcAddr(instance, name);
}

__attribute__((visibility("default")))
VKAPI_ATTR PFN_vkVoidFunction VKAPI_CALL vkGetDeviceProcAddr(
        VkDevice device, const char* name) {
    return myvkGetDeviceProcAddr(device, name);
}

/// Vulkan layer entrypoint
__attribute__((visibility("default")))
VKAPI_ATTR VkResult VKAPI_CALL vkNegotiateLoaderLayerInterfaceVersion(
        VkNegotiateLayerInterface* pVersionStruct) {
    // ensure loader compatibility
    if (!pVersionStruct
        || pVersionStruct->sType != LAYER_NEGOTIATE_INTERFACE_STRUCT
        || pVersionStruct->loaderLayerInterfaceVersion < 2)
        return VK_ERROR_INITIALIZATION_FAILED;

    // if the layer has already been initialized, skip
    if (layer_info) {
        pVersionStruct->loaderLayerInterfaceVersion = 2;
        pVersionStruct->pfnGetPhysicalDeviceProcAddr = nullptr;
        pVersionStruct->pfnGetDeviceProcAddr = myvkGetDeviceProcAddr;
        pVersionStruct->pfnGetInstanceProcAddr = myvkGetInstanceProcAddr;
        return VK_SUCCESS;
    }

    // load the layer configuration
    if (!initializeLayerInfo())
        return VK_ERROR_INITIALIZATION_FAILED;

    // emplace function pointers/version
    pVersionStruct->loaderLayerInterfaceVersion = 2;
    pVersionStruct->pfnGetPhysicalDeviceProcAddr = nullptr;
    pVersionStruct->pfnGetDeviceProcAddr = myvkGetDeviceProcAddr;
    pVersionStruct->pfnGetInstanceProcAddr = myvkGetInstanceProcAddr;
    return VK_SUCCESS;
}

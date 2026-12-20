/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "instance.hpp"
#include <sstream>
#include "color_pipeline.hpp"
#include "layer_role.hpp"
#include "fgvk-common/helpers/errors.hpp"
#include "fgvk-common/helpers/pointers.hpp"
#include "fgvk-common/vulkan/vulkan.hpp"
#include "fgvk-common/vulkan/device_features.hpp"
#include "present_diagnostics.hpp"
#include "wayland_presentation_feedback.hpp"
#include "surface_formats.hpp"
#include "swapchain/swapchain.hpp"
#include "swapchain/create_policy.hpp"
#include "swapchain/retirement.hpp"
#include "swapchain/private_present_queue.hpp"
#include "swapchain/release_gate.hpp"
#include "swapchain/low_latency.hpp"
#include "swapchain/internal_images.hpp"
#include "swapchain/present_layout.hpp"
#include "swapchain/present_marker.hpp"
#include "swapchain/queue_start_probes.hpp"
#include "swapchain/reflex_out_of_band.hpp"
#include "swapchain/anti_lag_frame_limit.hpp"
#include "swapchain/past_presentation_ids.hpp"
#include "swapchain/submit_tag_tracker.hpp"
#include "pnext_chain.hpp"

#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cstring>
#include <dlfcn.h>
#include <span>
#include <link.h>
#include <optional>
#include <cstddef>
#include <cstdint>
#include <exception>
#include <iostream>
#include <memory>
#include <mutex>
#include <new>
#include <string_view>
#include <string>
#include <thread>
#include <type_traits>
#include <unordered_map>
#include <unordered_set>
#include <utility>
#include <vector>

#include <vulkan/vk_layer.h>
#include <vulkan/vulkan_core.h>
#include <vulkan/vulkan_wayland.h>
#include "dma_output.hpp"
#include "swapchain/dmabuf_policy.hpp"

#if VK_HEADER_VERSION >= 365
#include "device_create_sizes.hpp"
#endif

// X11 create-info types remain opaque. Native Wayland handles are borrowed.
struct VkXcbSurfaceCreateInfoKHR;
struct VkXlibSurfaceCreateInfoKHR;

using namespace fgvk::layer;

namespace {
    // global layer info initialized at layer negotiation
    struct LayerInfo {
        std::unordered_map<std::string, PFN_vkVoidFunction> map; //!< function pointer override map
        PFN_vkGetInstanceProcAddr GetInstanceProcAddr;

        Root root;
        // Freeze the advertised queue counts across live profile changes.
        const bool reserveAmdCompute = root.frameGenerationInteropProvisioned() &&
            root.workerOutputRequested() && computePresentEnabled();
    }* layer_info; // NOLINT (global variable)

    // instance-wide info initialized at instance creation(s)
    struct InstanceInfo {
        std::vector<VkInstance> handles; // there may be several instances
        vk::VulkanInstanceFuncs funcs;
        SurfaceMaintenance1Support surfaceMaintenance1;
        bool surfaceCapabilities2{false};
        // DXGI and D3D12 can negotiate different instance versions.
        std::mutex apiLock;
        struct InstanceApi {
            VkInstance instance{};
            uint32_t version{};
            bool dxvk{};
            PFN_vkGetPhysicalDeviceSurfaceCapabilities2KHR capabilities{};
        };
        std::unordered_map<VkInstance, InstanceApi> apis;
        // Surface capabilities can be queried concurrently with device setup.
        std::unordered_map<VkDevice, std::pair<VkPhysicalDevice, uint32_t>> dmaDevices; // guarded by apiLock
        InstanceApi instanceApi(VkPhysicalDevice physical) {
            void* deviceKey;
            std::memcpy(&deviceKey, physical, sizeof(deviceKey));
            const std::lock_guard lock(apiLock);
            InstanceApi owner{};
            for (const auto& [handle, api] : apis) {
                void* instanceKey;
                std::memcpy(&instanceKey, handle, sizeof(instanceKey));
                if (instanceKey != deviceKey) continue;
                if (owner.instance) return {};
                owner = api;
            }
            return owner;
        }
        VkInstance sleetInstance(VkPhysicalDevice physical) {
            const auto api = instanceApi(physical);
            return api.version >= VK_API_VERSION_1_3 ? api.instance : VK_NULL_HANDLE;
        }
        std::optional<uint32_t> dmaFamily(VkPhysicalDevice physical) {
            const std::lock_guard lock(apiLock);
            for (const auto& [device, family] : dmaDevices)
                if (family.first == physical) return family.second;
            return {};
        }

        std::unordered_map<VkDevice, vk::Vulkan> devices;
        std::unordered_map<VkDevice, std::shared_ptr<DeferredPresentQueue>> deferredPresentQueues;
        std::unordered_set<VkDevice> nativeDevices;
        std::unordered_set<VkDevice> presentRetirementDevices;
        std::unordered_set<VkDevice> presentTimingDevices;
        std::unordered_set<VkDevice> presentMeteringDevices;
        std::unordered_set<VkDevice> copyCalibrationDevices;
        std::unordered_set<VkDevice> applicationTimingDevices;
        std::unordered_set<VkDevice> presentFeedbackDevices;
        struct QueueIdentity {
            VkDevice device{VK_NULL_HANDLE};
            uint32_t familyIndex{UINT32_MAX};
        };
        std::unordered_map<VkQueue, QueueIdentity> queueIdentities;
        std::unordered_map<VkDevice, std::vector<IncompatiblePresentQueue>> incompatiblePresentQueues;
        std::mutex surfaceStateMutex; // guards surfaceOrigins, surfaceX11Windows and waylandPresentation
        std::unordered_map<VkSurfaceKHR, SurfaceOrigin> surfaceOrigins;
        std::unordered_map<VkSurfaceKHR, uint64_t> surfaceX11Windows; // X5: window XID of Xlib/XCB surfaces
        std::unordered_map<VkSurfaceKHR, std::shared_ptr<WaylandPresentationFeedback>> waylandPresentation;
        // WR2: the Wayland observer of each swapchain whose reader started, which completes its present waits from
        // the compositor's feedback. Never held across a driver call; the observer dies outside the lock.
        std::mutex presentWaitObserversMutex;
        std::unordered_map<VkSwapchainKHR, std::shared_ptr<WaylandPresentationFeedback>> presentWaitObservers;
        struct RetiredSwapchain {
            VkDevice device{VK_NULL_HANDLE};
            VkSurfaceKHR surface{VK_NULL_HANDLE};
            ls::R<vk::Vulkan> vk;
            std::optional<Swapchain> context;
            std::chrono::steady_clock::time_point notBefore{};
            // Lower presents of a retired context may still wait the copied semaphores.
            std::shared_ptr<InternalSwapchainImages> internalImages;
            bool lowerRetired{};
        };
        std::atomic_size_t retiredSwapchainCount{0};
        std::mutex retiredSwapchainsMutex;
        std::unordered_map<VkSwapchainKHR, RetiredSwapchain>
            retiredSwapchains;
    }* instance_info; // NOLINT (global variable)

    bool initializeLayerInfo();

    vk::VulkanDeviceFuncs dmaDispatch(vk::VulkanDeviceFuncs table, bool enabled) {
        if (!enabled) return table;
        table.AcquireNextImageKHR = [](VkDevice dev, VkSwapchainKHR sc, uint64_t timeout,
                VkSemaphore sem, VkFence fence, uint32_t* index) {
            if (auto result = dma::acquire(sc, timeout, sem, fence, index)) return *result;
            return reinterpret_cast<PFN_vkAcquireNextImageKHR>(instance_info->funcs.GetDeviceProcAddr(
                dev,"vkAcquireNextImageKHR"))(dev,sc,timeout,sem,fence,index);
        };
        table.DestroySwapchainKHR = [](VkDevice dev, VkSwapchainKHR sc, const VkAllocationCallbacks* alloc) {
            dma::retire(sc);
            reinterpret_cast<PFN_vkDestroySwapchainKHR>(instance_info->funcs.GetDeviceProcAddr(
                dev,"vkDestroySwapchainKHR"))(dev,sc,alloc);
        };
        return table;
    }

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
        // GP1: the on-screen watcher is joined before the lower swapchain is destroyed.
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
        // GP1: the on-screen watcher is joined before the lower swapchain is destroyed.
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

    std::optional<uint32_t> selectLayerQueueFamily(
            const VkPhysicalDevice physicalDevice,
            const VkDeviceCreateInfo& createInfo) {
        uint32_t familyCount{};
        instance_info->funcs.GetPhysicalDeviceQueueFamilyProperties(
            physicalDevice, &familyCount, nullptr
        );
        std::vector<VkQueueFamilyProperties> families(familyCount);
        instance_info->funcs.GetPhysicalDeviceQueueFamilyProperties(
            physicalDevice, &familyCount, families.data()
        );
        const VkQueueFlags required = VK_QUEUE_GRAPHICS_BIT;
        for (uint32_t i = 0; i < createInfo.queueCreateInfoCount; ++i) {
            const auto& requested = createInfo.pQueueCreateInfos[i];
            if (requested.queueCount == 0 || requested.flags != 0 ||
                    requested.queueFamilyIndex >= familyCount) {
                continue;
            }
            if ((families.at(requested.queueFamilyIndex).queueFlags &
                    required) == required) {
                return requested.queueFamilyIndex;
            }
        }
        return std::nullopt;
    }

    std::optional<const char*> supportedSwapchainMaintenance1Extension(
            const VkPhysicalDevice physicalDevice,
            const bool presentationResourcesProvisioned) {
        if (!presentationResourcesProvisioned ||
                !instance_info->funcs.GetPhysicalDeviceFeatures2) {
            return std::nullopt;
        }

        uint32_t extensionCount{};
        auto result = instance_info->funcs.EnumerateDeviceExtensionProperties(
            physicalDevice, nullptr, &extensionCount, nullptr
        );
        if (result != VK_SUCCESS)
            return std::nullopt;
        std::vector<VkExtensionProperties> extensions(extensionCount);
        result = instance_info->funcs.EnumerateDeviceExtensionProperties(
            physicalDevice, nullptr, &extensionCount, extensions.data()
        );
        if (result != VK_SUCCESS)
            return std::nullopt;

        const auto hasExtension = [&](const char* const name) {
            return std::ranges::any_of(
                extensions,
                [name](const VkExtensionProperties& extension) {
                    return std::strcmp(extension.extensionName, name) == 0;
                }
            );
        };
        const bool hasKhr = hasExtension(
            khrSwapchainMaintenance1ExtensionName
        ) && instance_info->surfaceMaintenance1.khr;
        const bool hasExt = hasExtension(
            VK_EXT_SWAPCHAIN_MAINTENANCE_1_EXTENSION_NAME
        ) && instance_info->surfaceMaintenance1.ext;
        if (!hasKhr && !hasExt)
            return std::nullopt;

        VkPhysicalDeviceSwapchainMaintenance1FeaturesEXT maintenance1{
            .sType =
                VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SWAPCHAIN_MAINTENANCE_1_FEATURES_EXT,
        };
        VkPhysicalDeviceFeatures2 features{
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
            .pNext = &maintenance1,
        };
        instance_info->funcs.GetPhysicalDeviceFeatures2(
            physicalDevice, &features
        );
        const char* const selected = selectSwapchainMaintenance1Extension(
            hasKhr, hasExt, maintenance1.swapchainMaintenance1 == VK_TRUE
        );
        if (!selected)
            return std::nullopt;
        return selected;
    }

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

    // create device
    std::vector<VkExtensionProperties> lowerDeviceExtensions(VkPhysicalDevice physicalDevice) {
        for (unsigned attempt = 0; attempt < 3; ++attempt) {
            uint32_t count{};
            auto result = instance_info->funcs.EnumerateDeviceExtensionProperties(
                physicalDevice, nullptr, &count, nullptr);
            if (result != VK_SUCCESS || count > 4096)
                throw ls::vulkan_error(result == VK_SUCCESS ? VK_ERROR_INITIALIZATION_FAILED : result,
                    "device extension enumeration failed");
            std::vector<VkExtensionProperties> extensions(count);
            result = instance_info->funcs.EnumerateDeviceExtensionProperties(
                physicalDevice, nullptr, &count, extensions.data());
            if (result == VK_SUCCESS && count <= extensions.size()) {
                extensions.resize(count);
                return extensions;
            }
            if (result != VK_INCOMPLETE)
                throw ls::vulkan_error(result, "device extension enumeration failed");
        }
        throw ls::vulkan_error(VK_INCOMPLETE, "device extensions changed during enumeration");
    }

#if VK_HEADER_VERSION >= 365
    struct SleetRequest {
        VkPhysicalDeviceCooperativeMatrixFeaturesKHR matrices{
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_COOPERATIVE_MATRIX_FEATURES_KHR,
            .cooperativeMatrix = VK_TRUE,
        };
        VkPhysicalDeviceVulkanMemoryModelFeatures memory{
            .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_MEMORY_MODEL_FEATURES,
            .vulkanMemoryModel = VK_TRUE,
            .vulkanMemoryModelDeviceScope = VK_TRUE,
        };
        std::vector<const char*> names;
        struct alignas(std::max_align_t) Storage {
            std::array<std::byte, 512> bytes;
        };
        std::vector<Storage> prefix;

        // Copy only through the last disabled bit we need to enable.
        // Leave the application chain intact if a prefix size is unknown.
        bool requestFeatures(VkDeviceCreateInfo& ci) {
            bool hasMemory = false, hasMatrices = false;
            const auto* start = static_cast<const VkBaseInStructure*>(ci.pNext);
            size_t count = 0, depth = 0;
            for (auto* n = start; n; n = n->pNext) {
                ++depth;
                if (n->sType == matrices.sType) {
                    hasMatrices = true;
                    if (!reinterpret_cast<const VkPhysicalDeviceCooperativeMatrixFeaturesKHR*>(n)
                             ->cooperativeMatrix)
                        count = depth;
                } else if (n->sType == memory.sType) {
                    hasMemory = true;
                    const auto* features = reinterpret_cast<const VkPhysicalDeviceVulkanMemoryModelFeatures*>(n);
                    if (!features->vulkanMemoryModel || !features->vulkanMemoryModelDeviceScope)
                        count = depth;
                } else if (n->sType == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES) {
                    hasMemory = true;
                    const auto* features = reinterpret_cast<const VkPhysicalDeviceVulkan12Features*>(n);
                    if (!features->vulkanMemoryModel || !features->vulkanMemoryModelDeviceScope)
                        count = depth;
                }
            }
            prefix.resize(count);
            auto* src = start;
            for (size_t i = 0; i < count; ++i, src = src->pNext) {
                const auto bytes = deviceCreateStructureSize(src->sType);
                if (!bytes || bytes > sizeof(Storage)) {
                    std::clog << "framegen-vulkan: Sleet unsupported feature prefix " << src->sType << '\n';
                    return false;
                }
                std::memcpy(prefix[i].bytes.data(), src, bytes);
                auto* node = reinterpret_cast<VkBaseOutStructure*>(prefix[i].bytes.data());
                if (i + 1 < count)
                    node->pNext = reinterpret_cast<VkBaseOutStructure*>(prefix[i + 1].bytes.data());
                if (node->sType == memory.sType) {
                    auto* features = reinterpret_cast<VkPhysicalDeviceVulkanMemoryModelFeatures*>(node);
                    features->vulkanMemoryModel = VK_TRUE;
                    features->vulkanMemoryModelDeviceScope = VK_TRUE;
                }
                if (node->sType == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES) {
                    auto* features = reinterpret_cast<VkPhysicalDeviceVulkan12Features*>(node);
                    features->vulkanMemoryModel = VK_TRUE;
                    features->vulkanMemoryModelDeviceScope = VK_TRUE;
                }
                if (node->sType == matrices.sType)
                    reinterpret_cast<VkPhysicalDeviceCooperativeMatrixFeaturesKHR*>(node)->cooperativeMatrix =
                        VK_TRUE;
            }
            if (count)
                ci.pNext = prefix.front().bytes.data();
            if (!hasMemory) {
                memory.pNext = const_cast<void*>(ci.pNext);
                ci.pNext = &memory;
            }
            if (!hasMatrices) {
                matrices.pNext = const_cast<void*>(ci.pNext);
                ci.pNext = &matrices;
            }
            return true;
        }

        bool apply(VkInstance owner, VkPhysicalDevice phys, VkDeviceCreateInfo& ci, bool half) {
            const auto& fi = instance_info->funcs;
            if (!fi.GetPhysicalDeviceProperties2 || !fi.GetPhysicalDeviceFeatures2)
                return false;
            VkPhysicalDeviceSubgroupProperties group{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SUBGROUP_PROPERTIES};
            VkPhysicalDeviceProperties2 props{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
                                              .pNext = &group};
            fi.GetPhysicalDeviceProperties2(phys, &props);
            constexpr VkSubgroupFeatureFlags required =
                VK_SUBGROUP_FEATURE_BASIC_BIT | VK_SUBGROUP_FEATURE_SHUFFLE_BIT |
                VK_SUBGROUP_FEATURE_SHUFFLE_RELATIVE_BIT | VK_SUBGROUP_FEATURE_ARITHMETIC_BIT;
            if (props.properties.vendorID != 0x10de || group.subgroupSize != 32 ||
                props.properties.apiVersion < VK_API_VERSION_1_3 ||
                !(group.supportedStages & VK_SHADER_STAGE_COMPUTE_BIT) ||
                (group.supportedOperations & required) != required)
                return false;
            if (!half)
                return true;
            if (!vk::shaderFloat16Enabled(ci.pNext))
                return false;
            const auto extensions = lowerDeviceExtensions(phys);
            if (!std::ranges::any_of(extensions, [](const auto& ext) {
                    return std::strcmp(ext.extensionName, VK_KHR_COOPERATIVE_MATRIX_EXTENSION_NAME) == 0;
                }))
                return false;
            VkPhysicalDeviceCooperativeMatrixPropertiesKHR support{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_COOPERATIVE_MATRIX_PROPERTIES_KHR};
            props.pNext = &support;
            fi.GetPhysicalDeviceProperties2(phys, &props);
            if (!(support.cooperativeMatrixSupportedStages & VK_SHADER_STAGE_COMPUTE_BIT))
                return false;
            VkPhysicalDeviceVulkanMemoryModelFeatures mm{.sType = memory.sType};
            VkPhysicalDeviceCooperativeMatrixFeaturesKHR coop{.sType = matrices.sType, .pNext = &mm};
            VkPhysicalDeviceFeatures2 features{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
                                               .pNext = &coop};
            fi.GetPhysicalDeviceFeatures2(phys, &features);
            if (!mm.vulkanMemoryModel || !mm.vulkanMemoryModelDeviceScope || !coop.cooperativeMatrix)
                return false;
            const auto enumerate = reinterpret_cast<PFN_vkGetPhysicalDeviceCooperativeMatrixPropertiesKHR>(
                layer_info->GetInstanceProcAddr(owner, "vkGetPhysicalDeviceCooperativeMatrixPropertiesKHR"));
            uint32_t count = 0;
            if (!enumerate || enumerate(phys, &count, nullptr) != VK_SUCCESS || !count || count > 4096)
                return false;
            std::vector<VkCooperativeMatrixPropertiesKHR> shapes(count);
            for (auto& s : shapes)
                s.sType = VK_STRUCTURE_TYPE_COOPERATIVE_MATRIX_PROPERTIES_KHR;
            if (enumerate(phys, &count, shapes.data()) != VK_SUCCESS)
                return false;
            if (!std::ranges::any_of(shapes, [](const auto& s) {
                    return s.MSize == 16 && s.NSize == 16 && s.KSize == 16 && !s.saturatingAccumulation &&
                           s.scope == VK_SCOPE_SUBGROUP_KHR && s.AType == VK_COMPONENT_TYPE_FLOAT16_KHR &&
                           s.BType == VK_COMPONENT_TYPE_FLOAT16_KHR &&
                           s.CType == VK_COMPONENT_TYPE_FLOAT16_KHR &&
                           s.ResultType == VK_COMPONENT_TYPE_FLOAT16_KHR;
                }))
                return false;
            if (!requestFeatures(ci)) {
                std::clog << "framegen-vulkan: Sleet unavailable, cannot extend device features\n";
                return false;
            }
            for (uint32_t i = 0; i < ci.enabledExtensionCount; ++i)
                names.push_back(ci.ppEnabledExtensionNames[i]);
            if (!std::ranges::any_of(names, [](const char* n) {
                    return std::strcmp(n, VK_KHR_COOPERATIVE_MATRIX_EXTENSION_NAME) == 0;
                }))
                names.push_back(VK_KHR_COOPERATIVE_MATRIX_EXTENSION_NAME);
            ci.ppEnabledExtensionNames = names.data();
            ci.enabledExtensionCount = static_cast<uint32_t>(names.size());
            std::clog << "framegen-vulkan: Sleet cooperative matrices enabled, copied feature nodes="
                      << prefix.size() << '\n';
            return true;
        }
    };
#endif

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

    // Surface format queries are pure pass-throughs: the list, count and VkResult are the lower
    // driver's, unchanged. A complete answer (VK_SUCCESS with an array) is logged once per distinct
    // list, at most maxLoggedSurfaceFormatLists per process. Count-only and
    // VK_INCOMPLETE answers are not logged, and logging cannot change the answer.
    SurfaceFormatListLog surfaceFormatLists; // NOLINT (global variable)

    template <typename Entry, typename PairOf>
    void noteOfferedSurfaceFormats(const VkResult result, const uint32_t* count,
            const Entry* entries, PairOf pairOf) noexcept {
        const bool arrayReturned = count != nullptr && entries != nullptr;
        if (!logsSurfaceFormatQuery(result, arrayReturned))
            return;
        try {
            // A repeated list is keyed straight from the array and never copied.
            SurfaceFormatListKey key(*count);
            for (uint32_t index = 0; index < *count; ++index)
                key.add(pairOf(entries[index]));
            if (!surfaceFormatLists.claim(key.value()))
                return;
            std::vector<SurfaceFormatPair> pairs;
            pairs.reserve(*count);
            for (uint32_t index = 0; index < *count; ++index)
                pairs.push_back(pairOf(entries[index]));
            std::cerr << "framegen-vulkan: surface formats offered: "
                      << surfaceFormatListLine(pairs) << '\n';
        } catch (...) {} // Diagnostics cannot change the query's answer.
    }

    bool nvidiaWaylandCompute(VkPhysicalDevice physical, uint32_t graphics, uint32_t compute) {
        const auto query = instance_info->funcs.GetPhysicalDeviceProperties2;
        if (!query || !computePresentEnabled()) return false;
        VkPhysicalDeviceDriverProperties driver{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_DRIVER_PROPERTIES};
        VkPhysicalDeviceProperties2 properties{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2,
            .pNext = &driver};
        query(physical, &properties);
        return nvidiaWaylandDriver(properties.properties.vendorID, driver.driverID, graphics, compute);
    }

#if defined(FGVK_WAYLAND_DMABUF) && defined(VK_EXT_present_timing)
    bool needsDmaTiming(VkPhysicalDevice physical, VkSurfaceKHR surface) {
        const auto family = instance_info->dmaFamily(physical);
        const auto query = instance_info->funcs.GetPhysicalDeviceSurfaceSupportKHR;
        VkBool32 supported{};
        if (!family || !query || query(physical, *family, surface, &supported) != VK_SUCCESS)
            return false;
        if (dma::binding(surface) == dma::Binding::Dmabuf || !computePresentEnabled()) return true;
        // dmaFamily is registered only for graphics family 0. Keep native
        // timing visible to DXVK when the Wayland compute path is preferred.
        return !supported && !nvidiaWaylandCompute(physical, 0, *family);
    }

    VkResult VKAPI_CALL myvkGetPhysicalDeviceSurfaceCapabilities2KHR(VkPhysicalDevice physical,
            const VkPhysicalDeviceSurfaceInfo2KHR* info, VkSurfaceCapabilities2KHR* caps) {
        if (!instance_info) return VK_ERROR_INITIALIZATION_FAILED;
        const auto api = instance_info->instanceApi(physical);
        const auto next = api.capabilities ? api.capabilities
            : instance_info->funcs.GetPhysicalDeviceSurfaceCapabilities2KHR;
        if (!next) return VK_ERROR_EXTENSION_NOT_PRESENT;
        const auto result = next(physical, info, caps);
        if (result == VK_SUCCESS && api.dxvk && info && caps && caps->pNext &&
                dma::enabled() && !layer_info->root.gamescopeSession() && layer_info->root.workerOutputRequested() &&
                dma::candidate(info->surface, api.instance) && needsDmaTiming(physical, info->surface) &&
                negotiateDmabufTiming(*info, *caps))
            std::cerr << "framegen-vulkan: DMA-BUF negotiation: DXVK optional present timing disabled\n";
        return result;
    }
#endif

    VkResult VKAPI_CALL myvkGetPhysicalDeviceSurfaceFormatsKHR(VkPhysicalDevice physicalDevice,
            VkSurfaceKHR surface, uint32_t* pSurfaceFormatCount, VkSurfaceFormatKHR* pSurfaceFormats) {
        const auto next = instance_info
            ? instance_info->funcs.GetPhysicalDeviceSurfaceFormatsKHR : nullptr;
        if (!next)
            return VK_ERROR_EXTENSION_NOT_PRESENT;
        const auto result = next(physicalDevice, surface, pSurfaceFormatCount, pSurfaceFormats);
        noteOfferedSurfaceFormats(result, pSurfaceFormatCount, pSurfaceFormats,
            [](const VkSurfaceFormatKHR& format) {
                return SurfaceFormatPair{static_cast<uint32_t>(format.format),
                    static_cast<uint32_t>(format.colorSpace)};
            });
        return result;
    }

    VkResult VKAPI_CALL myvkGetPhysicalDeviceSurfaceFormats2KHR(VkPhysicalDevice physicalDevice,
            const VkPhysicalDeviceSurfaceInfo2KHR* surfaceInfo, uint32_t* pSurfaceFormatCount,
            VkSurfaceFormat2KHR* pSurfaceFormats) {
        const auto next = instance_info
            ? instance_info->funcs.GetPhysicalDeviceSurfaceFormats2KHR : nullptr;
        if (!next)
            return VK_ERROR_EXTENSION_NOT_PRESENT;
        const auto result = next(physicalDevice, surfaceInfo, pSurfaceFormatCount, pSurfaceFormats);
        noteOfferedSurfaceFormats(result, pSurfaceFormatCount, pSurfaceFormats,
            [](const VkSurfaceFormat2KHR& format) {
                return SurfaceFormatPair{static_cast<uint32_t>(format.surfaceFormat.format),
                    static_cast<uint32_t>(format.surfaceFormat.colorSpace)};
            });
        return result;
    }

    VkResult myvkCreateDevice(
            VkPhysicalDevice physdev,
            const VkDeviceCreateInfo* info,
            const VkAllocationCallbacks* alloc,
            VkDevice* device) {
        if (!layer_info || !instance_info) {
            std::cerr << "framegen-vulkan: device creation requested before "
                         "instance initialization\n";
            return VK_ERROR_INITIALIZATION_FAILED;
        }
        // apply layer chaining
        auto* layerInfo = reinterpret_cast<VkLayerDeviceCreateInfo*>(const_cast<void*>(info->pNext));
        while (layerInfo && (layerInfo->sType != VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO
                || layerInfo->function != VK_LAYER_LINK_INFO)) {
            layerInfo = reinterpret_cast<VkLayerDeviceCreateInfo*>(const_cast<void*>(layerInfo->pNext));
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

        instance_info->funcs.GetDeviceProcAddr = linkInfo->pfnNextGetDeviceProcAddr;
        if (!linkInfo->pfnNextGetDeviceProcAddr) {
            std::cerr << "framegen-vulkan: next layer's vkGetDeviceProcAddr is null, "
                "the previous layer does not follow spec\n";
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        layerInfo->u.pLayerInfo = linkInfo->pNext; // advance for next layer

        // fetch device loader functions
        layerInfo = reinterpret_cast<VkLayerDeviceCreateInfo*>(const_cast<void*>(info->pNext));
        while (layerInfo && (layerInfo->sType != VK_STRUCTURE_TYPE_LOADER_DEVICE_CREATE_INFO
                || layerInfo->function != VK_LOADER_DATA_CALLBACK)) {
            layerInfo = reinterpret_cast<VkLayerDeviceCreateInfo*>(const_cast<void*>(layerInfo->pNext));
        }
        if (!layerInfo) {
            std::cerr << "framegen-vulkan: no layer loader data found in pNext chain.\n";
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        auto* setLoaderData = layerInfo->u.pfnSetDeviceLoaderData;
        if (!setLoaderData) {
            std::cerr << "framegen-vulkan: instance loader data function is null.\n";
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        const bool presentationDevice =
            swapchainPresentationEnabled(*info);
        const bool frameGenerationInteropEnabled = presentationDevice &&
            layer_info->root.frameGenerationInteropProvisioned();
        const auto swapchainMaintenance1Extension =
            supportedSwapchainMaintenance1Extension(
                physdev, presentationDevice && presentationRetirementRequired(
                    frameGenerationInteropEnabled)
            );
        const auto layerQueueFamily = presentationDevice
            ? selectLayerQueueFamily(physdev, *info)
            : std::nullopt;
        uint32_t privateFamilyCount{};
        instance_info->funcs.GetPhysicalDeviceQueueFamilyProperties(physdev, &privateFamilyCount, nullptr);
        std::vector<VkQueueFamilyProperties> privateFamilies(privateFamilyCount);
        instance_info->funcs.GetPhysicalDeviceQueueFamilyProperties(physdev, &privateFamilyCount, privateFamilies.data());
        const PrivatePresentQueueRequest privatePresentQueue(*info, privateFamilies,
            frameGenerationInteropEnabled ? layerQueueFamily : std::nullopt);
        auto graphicsInfo = *info;
        privatePresentQueue.apply(graphicsInfo);
        constexpr std::array dmaNames{
            "VK_EXT_external_memory_dma_buf", "VK_EXT_image_drm_format_modifier",
            "VK_EXT_queue_family_foreign", "VK_KHR_external_memory_fd",
            "VK_KHR_external_semaphore_fd", "VK_KHR_external_fence_fd", "VK_EXT_physical_device_drm"};
        std::optional<uint32_t> family;
        bool dmaCapable = false;
        bool amdOutput = false;
        const bool gamescope = layer_info->root.gamescopeSession();
        const bool requestOutputQueue = gamescope
            ? layer_info->root.workerOutputRequested() && computePresentEnabled()
            : computePresentEnabled() || dma::enabled();
        if (frameGenerationInteropEnabled && requestOutputQueue && layerQueueFamily &&
                *layerQueueFamily < privateFamilies.size() &&
                privateFamilies[*layerQueueFamily].timestampValidBits == 64 &&
                instance_info->funcs.GetPhysicalDeviceProperties2) {
            VkPhysicalDeviceProperties2 properties{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PROPERTIES_2};
            instance_info->funcs.GetPhysicalDeviceProperties2(physdev, &properties);
            const auto vendor = properties.properties.vendorID;
            amdOutput = vendor == 0x1002 && computePresentEnabled();
            if (vendor == 0x10de || amdOutput)
                family = outputFamily(privateFamilies, *info);
            if (family && !gamescope && dma::enabled() && vendor == 0x10de && layerQueueFamily == 0 && family == 2) {
                const auto available = lowerDeviceExtensions(physdev);
                dmaCapable = std::ranges::all_of(dmaNames, [&](const char* name) {
                    return std::ranges::any_of(available, [&](const auto& extension) {
                        return std::strcmp(extension.extensionName, name) == 0;
                    });
                });
            }
        }
        const PrivatePresentQueueRequest workerRequest(graphicsInfo, privateFamilies, family);
        auto workerIndex = workerRequest.index;
        std::array<float, 2> extraPriorities{1.f,1.f};
        std::vector<VkDeviceQueueCreateInfo> extraQueues;
        if (family && !workerIndex) {
            const std::span existing{graphicsInfo.pQueueCreateInfos, graphicsInfo.queueCreateInfoCount};
            if (std::ranges::none_of(existing, [&](const auto& q) { return q.queueFamilyIndex == *family; })) {
                extraQueues.assign(existing.begin(), existing.end());
                const uint32_t count = amdOutput ? 1u : std::min(2u, privateFamilies[*family].queueCount);
                extraQueues.push_back(VkDeviceQueueCreateInfo{
                    .sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
                    .queueFamilyIndex = *family,
                    .queueCount = count,
                    .pQueuePriorities = extraPriorities.data(),
                });
                workerIndex = count - 1;
            }
        }
        bool ownedPresentTiming = false;
        bool presentMeteringEnabled = false;
#if defined(VK_NV_present_metering)
        if (frameGenerationInteropEnabled && instance_info->funcs.GetPhysicalDeviceFeatures2) {
            const auto extensions = lowerDeviceExtensions(physdev);
            bool supplied = false;
            for (auto* node = static_cast<const VkBaseInStructure*>(info->pNext); node; node = node->pNext)
                supplied |= node->sType == VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_METERING_FEATURES_NV;
            if (!supplied && std::ranges::any_of(extensions, [](const auto& extension) {
                    return std::strcmp(extension.extensionName, VK_NV_PRESENT_METERING_EXTENSION_NAME) == 0;
                })) {
                VkPhysicalDevicePresentMeteringFeaturesNV metering{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_METERING_FEATURES_NV};
                VkPhysicalDeviceFeatures2 features{.sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2, .pNext = &metering};
                instance_info->funcs.GetPhysicalDeviceFeatures2(physdev, &features);
                presentMeteringEnabled = metering.presentMetering;
            }
        }
#endif
        bool copyCalibrationEnabled = false;
#if defined(VK_EXT_present_timing) && defined(VK_KHR_present_id2)
        if (frameGenerationInteropEnabled && instance_info->surfaceCapabilities2 &&
                OwnedPresentTiming::ownsNamespace(*info) &&
                instance_info->funcs.GetPhysicalDeviceFeatures2) {
            const auto extensions = lowerDeviceExtensions(physdev);
            const auto supported = [&](const char* name) {
                return std::ranges::any_of(extensions, [name](const auto& extension) {
                    return std::strcmp(extension.extensionName, name) == 0;
                });
            };
            if (supported(VK_EXT_PRESENT_TIMING_EXTENSION_NAME) &&
                    supported(VK_KHR_PRESENT_ID_2_EXTENSION_NAME) &&
                    supported(VK_KHR_CALIBRATED_TIMESTAMPS_EXTENSION_NAME)) {
                VkPhysicalDevicePresentId2FeaturesKHR ids{
                    .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_ID_2_FEATURES_KHR,
                };
                VkPhysicalDevicePresentTimingFeaturesEXT timing{
                    .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_TIMING_FEATURES_EXT,
                    .pNext = &ids,
                };
                VkPhysicalDeviceFeatures2 features{
                    .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
                    .pNext = &timing,
                };
                instance_info->funcs.GetPhysicalDeviceFeatures2(physdev, &features);
                ownedPresentTiming = ids.presentId2 && timing.presentTiming && timing.presentAtAbsoluteTime;
            }
        }
#endif
        bool presentRetirementEnabled = false;
        bool shaderFloat16Enabled = false;
        bool sleetEnabled = false;
        // FI1: the calibrated-timestamps extension enabled on the application device, passed to its wrapper.
        const char* appCalibratedTimestamps{};
        bool lowerDeviceCreated = false;
        const auto rollbackCreatedDevice = [&]() noexcept {
            if (!lowerDeviceCreated || !device || *device == VK_NULL_HANDLE)
                return;

            auto* vkDestroyDevice = reinterpret_cast<PFN_vkDestroyDevice>(
                instance_info->funcs.GetDeviceProcAddr(
                    *device, "vkDestroyDevice"
                )
            );
            if (vkDestroyDevice) {
                vkDestroyDevice(*device, alloc);
                *device = VK_NULL_HANDLE;
            } else {
                std::cerr << "framegen-vulkan: failed to roll back a lower Vulkan device "
                             "after layer initialization failed\n";
            }
            lowerDeviceCreated = false;
        };

        // create device
        try {
            VkDeviceCreateInfo newInfo = *info;
            privatePresentQueue.apply(newInfo);
            workerRequest.apply(newInfo);
            if (!extraQueues.empty()) {
                newInfo.pQueueCreateInfos = extraQueues.data();
                newInfo.queueCreateInfoCount = static_cast<uint32_t>(extraQueues.size());
            }
            // FI1 (on by default, FGVK_FG_INLINE=0 turns it off): the attached backend runs on this device, so it needs
            // the features its own device would enable. Each is requested only when the physical device supports it, and
            // the application's own requests are kept.
            const bool inlineRequested = inlineGenerationRequested() && frameGenerationInteropEnabled &&
                instance_info->funcs.GetPhysicalDeviceFeatures2 != nullptr;
            VkPhysicalDeviceVulkan12Features inlineSupported12{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_VULKAN_1_2_FEATURES,
            };
            VkPhysicalDeviceFeatures2 inlineSupported{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_FEATURES_2,
                .pNext = &inlineSupported12,
            };
            if (inlineRequested)
                instance_info->funcs.GetPhysicalDeviceFeatures2(physdev, &inlineSupported);
            vk::ShaderFloat16FeatureRequest inlineFp16(newInfo,
                inlineRequested && layer_info->root.fp16RequestedAtStartup() &&
                    inlineSupported12.shaderFloat16 == VK_TRUE);
#if VK_HEADER_VERSION >= 365
            SleetRequest sleet;
            const auto* localFlow = std::getenv("FGVK_LOCAL_FLOW");
            if (inlineRequested && layer_info->root.opticalAtStartup() &&
                    (!localFlow || std::string_view(localFlow) != "0")) {
                const auto owner = instance_info->sleetInstance(physdev);
                sleetEnabled = owner && sleet.apply(owner, physdev, newInfo, layer_info->root.fp16RequestedAtStartup());
            }
#endif
            VkPhysicalDeviceFeatures inlineFeatures{};
            if (inlineRequested && inlineSupported.features.shaderStorageImageExtendedFormats == VK_TRUE &&
                    !(newInfo.pEnabledFeatures && newInfo.pEnabledFeatures->shaderStorageImageExtendedFormats == VK_TRUE)) {
                if (newInfo.pEnabledFeatures)
                    inlineFeatures = *newInfo.pEnabledFeatures;
                inlineFeatures.shaderStorageImageExtendedFormats = VK_TRUE;
                newInfo.pEnabledFeatures = &inlineFeatures;
            }
#if defined(VK_EXT_present_timing) && defined(VK_KHR_present_id2)
            std::vector<const char*> timingExtensions;
            VkPhysicalDevicePresentId2FeaturesKHR timingIds{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_ID_2_FEATURES_KHR,
                .pNext = const_cast<void*>(newInfo.pNext),
                .presentId2 = VK_TRUE,
            };
            VkPhysicalDevicePresentTimingFeaturesEXT timingFeatures{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_TIMING_FEATURES_EXT,
                .pNext = &timingIds,
                .presentTiming = VK_TRUE,
                .presentAtAbsoluteTime = VK_TRUE,
            };
            if (ownedPresentTiming) {
                for (uint32_t i = 0; i < newInfo.enabledExtensionCount; ++i)
                    timingExtensions.push_back(newInfo.ppEnabledExtensionNames[i]);
                for (const auto* name : {VK_EXT_PRESENT_TIMING_EXTENSION_NAME,
                        VK_KHR_PRESENT_ID_2_EXTENSION_NAME, VK_KHR_CALIBRATED_TIMESTAMPS_EXTENSION_NAME}) {
                    if (!std::ranges::any_of(timingExtensions, [name](const auto* existing) {
                            return std::strcmp(name, existing) == 0;
                        }))
                        timingExtensions.push_back(name);
                }
                newInfo.enabledExtensionCount = static_cast<uint32_t>(timingExtensions.size());
                newInfo.ppEnabledExtensionNames = timingExtensions.data();
                newInfo.pNext = &timingFeatures;
            }
#endif
#if defined(VK_NV_present_metering)
            std::vector<const char*> meteringExtensions;
            VkPhysicalDevicePresentMeteringFeaturesNV meteringFeatures{
                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_PRESENT_METERING_FEATURES_NV,
                .pNext = const_cast<void*>(newInfo.pNext), .presentMetering = VK_TRUE,
            };
            if (presentMeteringEnabled) {
                for (uint32_t i = 0; i < newInfo.enabledExtensionCount; ++i)
                    meteringExtensions.push_back(newInfo.ppEnabledExtensionNames[i]);
                if (std::ranges::none_of(meteringExtensions, [](const char* name) {
                        return std::strcmp(name, VK_NV_PRESENT_METERING_EXTENSION_NAME) == 0;
                    })) meteringExtensions.push_back(VK_NV_PRESENT_METERING_EXTENSION_NAME);
                newInfo.enabledExtensionCount = static_cast<uint32_t>(meteringExtensions.size());
                newInfo.ppEnabledExtensionNames = meteringExtensions.data();
                newInfo.pNext = &meteringFeatures;
            }
#endif
            // The per-submit probe can also observe a presentation device with frame generation off.
            // Negotiate the calibration extension without adding a feature node.
            const bool captureQueueSubmits = presentationDevice && layer_info->root.active() &&
                present_diagnostics::pacingProfileEnabled() && queue_start::perSubmitEnabled();
            std::vector<const char*> copyCalibrationExtensions;
            if (captureQueueSubmits || (frameGenerationInteropEnabled &&
                    (present_diagnostics::pacingGpuSplitProfileEnabled() || inlineRequested))) {
                const auto supported = lowerDeviceExtensions(physdev);
                const char* calibrationExtension{};
                for (const auto* name : {VK_KHR_CALIBRATED_TIMESTAMPS_EXTENSION_NAME, VK_EXT_CALIBRATED_TIMESTAMPS_EXTENSION_NAME})
                    if (!calibrationExtension && std::ranges::any_of(supported, [name](const auto& extension) {
                            return std::strcmp(extension.extensionName, name) == 0;
                        })) calibrationExtension = name;
                auto domains = reinterpret_cast<PFN_vkGetPhysicalDeviceCalibrateableTimeDomainsKHR>(
                    layer_info->GetInstanceProcAddr(instance_info->handles.front(), "vkGetPhysicalDeviceCalibrateableTimeDomainsKHR"));
                if (!domains) domains = reinterpret_cast<PFN_vkGetPhysicalDeviceCalibrateableTimeDomainsKHR>(
                    layer_info->GetInstanceProcAddr(instance_info->handles.front(), "vkGetPhysicalDeviceCalibrateableTimeDomainsEXT"));
                std::array<VkTimeDomainKHR, 8> supportedDomains{};
                uint32_t count = supportedDomains.size();
                if (calibrationExtension && domains && domains(physdev, &count, supportedDomains.data()) == VK_SUCCESS && count <= supportedDomains.size()) {
                    const auto available = std::span{supportedDomains}.first(count);
                    copyCalibrationEnabled = std::ranges::find(available, VK_TIME_DOMAIN_DEVICE_KHR) != available.end() &&
                        std::ranges::find(available, VK_TIME_DOMAIN_CLOCK_MONOTONIC_KHR) != available.end();
                }
                if (copyCalibrationEnabled) {
                    appCalibratedTimestamps = calibrationExtension;
                    for (uint32_t i = 0; i < newInfo.enabledExtensionCount; ++i)
                        copyCalibrationExtensions.push_back(newInfo.ppEnabledExtensionNames[i]);
                    if (!std::ranges::any_of(copyCalibrationExtensions, [calibrationExtension](const char* name) {
                            return std::strcmp(name, calibrationExtension) == 0;
                        })) copyCalibrationExtensions.push_back(calibrationExtension);
                    newInfo.enabledExtensionCount = static_cast<uint32_t>(copyCalibrationExtensions.size());
                    newInfo.ppEnabledExtensionNames = copyCalibrationExtensions.data();
                }
            }
            std::vector<const char*> dmaExtensions;
            if (workerIndex && dmaCapable) {
                dmaExtensions.assign(newInfo.ppEnabledExtensionNames,
                    newInfo.ppEnabledExtensionNames + newInfo.enabledExtensionCount);
                for (auto name : dmaNames)
                    if (!std::ranges::any_of(dmaExtensions, [name](auto old){ return !std::strcmp(name, old); }))
                        dmaExtensions.push_back(name);
                newInfo.enabledExtensionCount = static_cast<uint32_t>(dmaExtensions.size());
                newInfo.ppEnabledExtensionNames = dmaExtensions.data();
            }
            layer_info->root.modifyDeviceCreateInfo(
                newInfo,
                swapchainMaintenance1Extension.value_or(nullptr),
                [&, newInfo = &newInfo]() {
                    presentRetirementEnabled =
                        swapchainMaintenance1Enabled(*newInfo);
                    shaderFloat16Enabled = vk::shaderFloat16Enabled(newInfo->pNext);
                    auto res = instance_info->funcs.CreateDevice(physdev, newInfo, alloc, device);
                    present_diagnostics::traceVulkanSetup(layerRoleName, *info, *newInfo,
                        res, res == VK_SUCCESS ? *device : VK_NULL_HANDLE, physdev);
                    if (res != VK_SUCCESS)
                        throw ls::vulkan_error(res, "vkCreateDevice() failed");
                    lowerDeviceCreated = true;
                }
            );
        } catch (const ls::vulkan_error& e) {
            rollbackCreatedDevice();
            if (e.error() == VK_ERROR_EXTENSION_NOT_PRESENT)
                std::cerr << "framegen-vulkan: required Vulkan device extensions are not present. "
                    "Your GPU driver is not supported.\n";
            return e.error();
        } catch (const std::exception& e) {
            rollbackCreatedDevice();
            std::cerr << "framegen-vulkan: device creation failed:\n";
            std::cerr << "- " << e.what() << '\n';
            return VK_ERROR_INITIALIZATION_FAILED;
        }

        if (layer_info->root.frameGenerationInteropProvisioned() &&
                !present_layout::registerDevice(*device, instance_info->funcs.GetDeviceProcAddr)) {
            rollbackCreatedDevice();
            return VK_ERROR_OUT_OF_HOST_MEMORY;
        }

        if (presentRetirementEnabled)
            instance_info->presentRetirementDevices.insert(*device);
        if (ownedPresentTiming)
            instance_info->presentTimingDevices.insert(*device);
        if (presentMeteringEnabled)
            instance_info->presentMeteringDevices.insert(*device);
        if (copyCalibrationEnabled)
            instance_info->copyCalibrationDevices.insert(*device);
        if (applicationOwnsPresentationTiming(*info))
            instance_info->applicationTimingDevices.insert(*device);
        if (enablesApplicationPresentId2Wait2(info->pNext))
            instance_info->presentFeedbackDevices.insert(*device);

        // No game profile matched when this device was created. Keep only the
        // layer lifecycle hooks needed to chain and clean up correctly; all
        // presentation entrypoints are forwarded directly by the GPA paths.
        if (!layer_info->root.active() || !presentationDevice) {
            instance_info->nativeDevices.insert(*device);
            lowerDeviceCreated = false;
            return VK_SUCCESS;
        }

        // create layer instance
        bool layerDeviceInserted = false;
        const auto discardLayerDevice = [&]() noexcept {
            std::erase_if(
                instance_info->queueIdentities,
                [deviceHandle = *device](const auto& entry) {
                    return entry.second.device == deviceHandle;
                }
            );
            if (layerDeviceInserted) {
                instance_info->devices.erase(*device);
                layerDeviceInserted = false;
            }
            instance_info->presentRetirementDevices.erase(*device);
            instance_info->presentTimingDevices.erase(*device);
            instance_info->presentMeteringDevices.erase(*device);
            instance_info->copyCalibrationDevices.erase(*device);
            instance_info->applicationTimingDevices.erase(*device);
            instance_info->presentFeedbackDevices.erase(*device);
            instance_info->deferredPresentQueues.erase(*device);
            instance_info->incompatiblePresentQueues.erase(*device);
        };
        try {
            if (!layerQueueFamily) {
                throw ls::error("the application did not create an ordinary graphics queue family");
            }
            auto [wrapper, inserted] = instance_info->devices.emplace(
                *device,
                vk::Vulkan(
                    instance_info->handles.front(), *device, physdev,
                    instance_info->funcs, dmaDispatch(vk::initVulkanDeviceFuncs(instance_info->funcs, *device,
                        true, frameGenerationInteropEnabled), workerIndex && dmaCapable),
                    *layerQueueFamily,
                    frameGenerationInteropEnabled,
                    true, setLoaderData, std::nullopt, shaderFloat16Enabled, appCalibratedTimestamps
                )
            );
            if (!inserted)
                throw ls::error("duplicate Vulkan device handle");
            layerDeviceInserted = true;
            if (sleetEnabled)
                wrapper->second.enableSleet();

            if (privatePresentQueue.index || workerIndex) {
                auto privateQueue = std::make_shared<DeferredPresentQueue>();
                if (privatePresentQueue.index)
                    wrapper->second.df().GetDeviceQueue(*device, *layerQueueFamily,
                        *privatePresentQueue.index, &privateQueue->queue);
                if (privateQueue->queue && wrapper->second.loaderdatafunc()) {
                    const auto result = (*wrapper->second.loaderdatafunc())(*device, privateQueue->queue);
                    if (result != VK_SUCCESS) privateQueue->queue = VK_NULL_HANDLE;
                }
                if (family && workerIndex) {
                    wrapper->second.df().GetDeviceQueue(*device, *family, *workerIndex, &privateQueue->realCopyQueue);
                    if (privateQueue->realCopyQueue && wrapper->second.loaderdatafunc() &&
                            (*wrapper->second.loaderdatafunc())(*device, privateQueue->realCopyQueue) != VK_SUCCESS)
                        privateQueue->realCopyQueue = VK_NULL_HANDLE;
                    if (privateQueue->realCopyQueue) {
                        privateQueue->realCopyFamily = *family;
                        privateQueue->dmaCapable = dmaCapable;
                        if (!privateQueue->queue) privateQueue->queue = privateQueue->realCopyQueue;
                        std::cerr << "framegen-vulkan: private output queue family=" << *family << " index=" << *workerIndex
                                  << " compute=" << privateQueue->realCopyQueue << " graphics=" << (privateQueue->computeOnly() ? VK_NULL_HANDLE : privateQueue->queue) << '\n';
                    }
                }
                if (privateQueue->realCopyQueue && present_diagnostics::pacingProfileEnabled()) {
                    std::ostringstream line;
                    line << "framegen-vulkan: present diagnostics: operation=dmabuf-queue"
                         << " family=" << *family << " index=" << *workerIndex << " compute=" << privateQueue->realCopyQueue
                         << " graphics=" << (privateQueue->computeOnly() ? VK_NULL_HANDLE : privateQueue->queue) << '\n';
                    present_diagnostics::writePacingProfileRecords(line.str());
                }
                // F9c: the private queue's tail timeline. Every submit on that queue signals
                // it, and the host acquire signal reads it. On failure it stays null and the
                // acquire is always queued.
                if (privateQueue->queue) {
                    const VkSemaphoreTypeCreateInfo tailType{
                        .sType = VK_STRUCTURE_TYPE_SEMAPHORE_TYPE_CREATE_INFO,
                        .semaphoreType = VK_SEMAPHORE_TYPE_TIMELINE,
                        .initialValue = 0,
                    };
                    const VkSemaphoreCreateInfo tailInfo{
                        .sType = VK_STRUCTURE_TYPE_SEMAPHORE_CREATE_INFO,
                        .pNext = &tailType,
                    };
                    VkSemaphore tail{VK_NULL_HANDLE};
                    if (wrapper->second.df().CreateSemaphore(*device, &tailInfo, nullptr, &tail) == VK_SUCCESS)
                        privateQueue->tail = tail;
                    // D7b: the submit history exists only with the pacing profile.
                    privateQueue->history = present_diagnostics::pacingProfileEnabled();
                }
                // F10: the host acquire signal needs the tail timeline and both counter functions.
                // It is also refused for the device's lifetime after a failed import.
                const bool hostAcquireAvailable = privateQueue->tail != VK_NULL_HANDLE &&
                    wrapper->second.df().GetSemaphoreCounterValueKHR != nullptr &&
                    wrapper->second.df().ImportSemaphoreFdKHR != nullptr;
                std::cerr << "framegen-vulkan: internal acquire queue: internal_prepare="
                          << 1
                          << " acquire_tail=" << (privateQueue->tail != VK_NULL_HANDLE ? 1 : 0)
                          << " host_acquire=" << (hostAcquireAvailable ? 1 : 0)
                          << '\n';
                // GPU timestamps for the real present lead and split profiling.
                if (privateQueue->queue && !privateQueue->computeOnly()) {
                    privateQueue->marker = createPresentMarker(wrapper->second,
                        instance_info->copyCalibrationDevices.contains(*device));
                    if (privateQueue->marker) {
                        privateQueue->markAfterPresent = &presentMarkerAfterPresent;
                        if (realPresentLeadEnvironment() != 0) privateQueue->readMarkerSamples = &readPresentMarkerSamples;
                    }
                }
                // RL2: an out-of-band queue type on the private present queue only (never the application's queues),
                // and only when the application enabled VK_NV_low_latency2 on this device.
                const auto requested = reflexOutOfBandRequest();
                if (privateQueue->queue && requested != ReflexOutOfBandType::None) {
                    const auto applicationExtensions = std::span{info->ppEnabledExtensionNames, info->enabledExtensionCount};
                    const bool enabled = std::ranges::any_of(applicationExtensions, [](const char* name) {
                        return std::strcmp(name, VK_NV_LOW_LATENCY_2_EXTENSION_NAME) == 0;
                    });
                    const auto notify = enabled ? reinterpret_cast<PFN_vkQueueNotifyOutOfBandNV>(
                        instance_info->funcs.GetDeviceProcAddr(*device, "vkQueueNotifyOutOfBandNV")) : nullptr;
                    const VkOutOfBandQueueTypeInfoNV typeInfo{
                        .sType = VK_STRUCTURE_TYPE_OUT_OF_BAND_QUEUE_TYPE_INFO_NV,
                        .pNext = nullptr,
                        .queueType = requested == ReflexOutOfBandType::Present
                            ? VK_OUT_OF_BAND_QUEUE_TYPE_PRESENT_NV : VK_OUT_OF_BAND_QUEUE_TYPE_RENDER_NV,
                    };
                    const bool applied = notify != nullptr;
                    if (applied) notify(privateQueue->queue, &typeInfo);
                    reflexOutOfBandApplied.store(applied ? static_cast<uint32_t>(requested) : 0u,
                        std::memory_order_relaxed);
                    std::cerr << "framegen-vulkan: reflex out-of-band queue: type="
                              << (requested == ReflexOutOfBandType::Present ? "present" : "render")
                              << " applied=" << (applied ? 1 : 0) << '\n';
                }
                if (privateQueue->queue)
                    instance_info->deferredPresentQueues.emplace(*device, std::move(privateQueue));
            }

            // Queue handles are stable for the device lifetime. Register
            // every ordinary queue the application requested so scaling can
            // submit only on the exact externally-synchronized presentation
            // queue and only with a compatible command-pool family.
            for (uint32_t i = 0; i < info->queueCreateInfoCount; ++i) {
                const auto& requested = info->pQueueCreateInfos[i];
                if (requested.flags != 0 || requested.queueFamilyIndex != *layerQueueFamily) {
                    instance_info->incompatiblePresentQueues[*device].push_back(
                        {requested.queueFamilyIndex, requested.flags});
                }
                if (requested.flags != 0) {
                    continue;
                }
                for (uint32_t queueIndex = 0;
                        queueIndex < requested.queueCount; ++queueIndex) {
                    VkQueue queue{VK_NULL_HANDLE};
                    wrapper->second.df().GetDeviceQueue(
                        *device, requested.queueFamilyIndex,
                        queueIndex, &queue
                    );
                    if (queue == VK_NULL_HANDLE)
                        continue;
                    if (queue != wrapper->second.defaultQueue() &&
                            wrapper->second.loaderdatafunc()) {
                        const auto loaderResult =
                            (*wrapper->second.loaderdatafunc())(*device, queue);
                        if (loaderResult != VK_SUCCESS) {
                            throw ls::vulkan_error(
                                loaderResult,
                                "vkSetDeviceLoaderData() failed for application queue"
                            );
                        }
                    }
                    instance_info->queueIdentities.insert_or_assign(
                        queue,
                        InstanceInfo::QueueIdentity{
                            .device = *device,
                            .familyIndex = requested.queueFamilyIndex,
                        }
                    );
                }
            }
            const auto owned = instance_info->deferredPresentQueues.find(*device);
            if (owned != instance_info->deferredPresentQueues.end() && owned->second->dmaCapable) {
                const std::lock_guard lock(instance_info->apiLock);
                instance_info->dmaDevices.emplace(*device, std::pair{physdev, owned->second->realCopyFamily});
            }
        } catch (const std::exception& e) {
            // Destroy layer-owned command pools/cache while the valid lower
            // VkDevice still exists; only then may rollback destroy the device
            // or native fallback expose it without a stale wrapper.
            discardLayerDevice();
            // The lower layer already returned a valid VkDevice. Do not leave
            // it exposed to framegen-vulkan's swapchain hooks without a matching Vulkan
            // wrapper: retain the device as a completely native pass-through.
            instance_info->nativeDevices.insert(*device);
            std::cerr << "framegen-vulkan: device initialization failed; "
                         "native Vulkan device retained:\n";
            std::cerr << "- " << e.what() << '\n';
        }

        lowerDeviceCreated = false;

        return VK_SUCCESS;
    }

    // Retain the newest overlapped batch during gameplay. A snapshot can
    // outlive removal, so check the context again under its own lock.
    void drainDeferredDevice(VkDevice device, bool retainOverlap = false) {
        layer_info->root.swapchains.visit([&](LiveSwapchain& live) {
            if (live.device != device || !live.managed) return;
            const std::lock_guard lock(live.mutex);
            if (!live.context) return;
            try {
                if (retainOverlap)
                    static_cast<void>(live.context->completeDeferredPresentRetainingOverlap());
                else
                    static_cast<void>(live.context->completeDeferredPresent(UINT64_MAX));
            } catch (const std::exception&) {}
        });
    }

    VkResult myvkDeviceWaitIdleBody(VkDevice device);
    VkResult myvkDeviceWaitIdle(VkDevice device) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::DeviceWaitIdle);
        return span.returned(myvkDeviceWaitIdleBody(device));
    }
    VkResult myvkDeviceWaitIdleBody(VkDevice device) {
        drainDeferredDevice(device);
        const auto lower = reinterpret_cast<PFN_vkDeviceWaitIdle>(
            instance_info->funcs.GetDeviceProcAddr(device, "vkDeviceWaitIdle"));
        // vkDeviceWaitIdle host-synchronises every queue of the device, so it holds
        // the private queue's lock too.
        if (const auto owned = instance_info->deferredPresentQueues.find(device);
                owned != instance_info->deferredPresentQueues.end()) {
            const std::lock_guard queueLock(owned->second->mutex);
            return lower(device);
        }
        return lower(device);
    }

    VkResult myvkQueueWaitIdleBody(VkQueue queue);
    VkResult myvkQueueWaitIdle(VkQueue queue) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::QueueWaitIdle);
        return span.returned(myvkQueueWaitIdleBody(queue));
    }
    VkResult myvkQueueWaitIdleBody(VkQueue queue) {
        const auto identity = instance_info->queueIdentities.find(queue);
        if (identity == instance_info->queueIdentities.end()) {
            const auto lower = reinterpret_cast<PFN_vkQueueWaitIdle>(
                layer_info->GetInstanceProcAddr(instance_info->handles.front(), "vkQueueWaitIdle"));
            return lower(queue);
        }
        const auto device = identity->second.device;
        drainDeferredDevice(device);
        const auto lower = reinterpret_cast<PFN_vkQueueWaitIdle>(
            instance_info->funcs.GetDeviceProcAddr(device, "vkQueueWaitIdle"));
        if (const auto owned = instance_info->deferredPresentQueues.find(device);
                owned != instance_info->deferredPresentQueues.end()) {
            {
                const std::lock_guard queueLock(owned->second->mutex);
                const auto result = lower(owned->second->queue);
                if (result != VK_SUCCESS) return result;
                if (owned->second->realCopyQueue && !owned->second->computeOnly()) {
                    const auto computeResult = lower(owned->second->realCopyQueue);
                    if (computeResult != VK_SUCCESS) return computeResult;
                }
            }
        }
        return lower(queue);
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

    // RX1: each game submit's frame tag, observed with the pacing profile only. A change of a queue's tag is
    // recorded. Nothing here changes the submit.
    void observeSubmitTags(const VkQueue queue, const uint32_t submitCount, const VkSubmitInfo2* submits) {
        static SubmitTagTracker tracker;
        for (uint32_t index = 0; submits && index < submitCount; ++index) {
            const uint64_t presentId = submissionPresentId(submits[index].pNext);
            if (const auto transition = tracker.observe(queue, presentId))
                present_diagnostics::recordSubmitTag(queue, presentId, *transition);
        }
    }

    // GQ1: the probe's view of an application queue (swapchain/queue_start_probes.hpp).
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
        // GQ1: the game's own submits carry the frame's start and end timestamps; fgvk's submits call the lower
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
            // TF1: hold while the worker is behind schedule for a free lower image.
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
            // TF1: hold while the worker is behind schedule for a free lower image.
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

    // destroy device
    void myvkDestroyDevice(VkDevice device, const VkAllocationCallbacks* alloc) {
        if (!instance_info)
            return;
        deviceDispatchEpoch.fetch_add(1, std::memory_order_acq_rel);

        {
            const std::lock_guard lock(instance_info->apiLock);
            instance_info->dmaDevices.erase(device);
        }
        collectRetiredSwapchains(device, 250'000'000);
        forceFinalizeRetiredSwapchains(device);
        drainDeferredDevice(device);
        // FI1: the attached backend borrows this device. Its contexts were closed with their swapchains, so the device is
        // idled before the backend's own objects are destroyed, both before the lower device.
        if (layer_info->root.hasAttachedBackend(device)) {
            if (const auto wrapper = instance_info->devices.find(device); wrapper != instance_info->devices.end())
                wrapper->second.df().DeviceWaitIdle(device);
            layer_info->root.destroyAttachedBackend(device);
        }
        // F9c: the tail timeline goes with its queue. Device destruction requires the
        // queues to be idle, so no wait is needed before it is destroyed.
        if (const auto owned = instance_info->deferredPresentQueues.find(device);
                owned != instance_info->deferredPresentQueues.end() && owned->second->tail != VK_NULL_HANDLE) {
            if (const auto wrapper = instance_info->devices.find(device); wrapper != instance_info->devices.end())
                wrapper->second.df().DestroySemaphore(device, owned->second->tail, nullptr);
            owned->second->tail = VK_NULL_HANDLE;
        }
        // T4: the marker's pools and fences go before the device. The device is idle here.
        if (const auto owned = instance_info->deferredPresentQueues.find(device);
                owned != instance_info->deferredPresentQueues.end()) {
            const std::lock_guard lock(owned->second->mutex);
            owned->second->markAfterPresent = nullptr;
            owned->second->marker.reset();
        }
        instance_info->deferredPresentQueues.erase(device);

        // destroy layer instance
        auto it = instance_info->devices.find(device);
        if (it != instance_info->devices.end())
            instance_info->devices.erase(it);
        std::erase_if(
            instance_info->queueIdentities,
            [device](const auto& entry) {
                return entry.second.device == device;
            }
        );
        instance_info->nativeDevices.erase(device);
        instance_info->incompatiblePresentQueues.erase(device);
        instance_info->presentRetirementDevices.erase(device);
        instance_info->presentTimingDevices.erase(device);
        instance_info->presentMeteringDevices.erase(device);
        instance_info->copyCalibrationDevices.erase(device);
        instance_info->applicationTimingDevices.erase(device);
        instance_info->presentFeedbackDevices.erase(device);
        AntiLagFrameLimitRegistry::erase(device);

        // destroy device
        auto vkDestroyDevice = reinterpret_cast<PFN_vkDestroyDevice>(
            instance_info->funcs.GetDeviceProcAddr(device, "vkDestroyDevice"));
        if (!vkDestroyDevice) {
            std::cerr << "framegen-vulkan: failed to get next layer's vkDestroyDevice, "
                "the previous layer does not follow spec\n";
            return;
        }

        if (layer_info->root.frameGenerationInteropProvisioned())
            present_layout::unregisterDevice(device);
        queue_start::destroyDevice(device);
        vkDestroyDevice(device, alloc);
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

    // PT3: the past presentation timing query, exported only where the lower device exports it (VK_EXT_present_timing).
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

    // X1: a swapchain error from a present wait also becomes sticky on the layer's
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

    // WR2: removes the observer of `swapchain`, if any, and returns it. The caller's copy is destroyed after this
    // returns, so an observer whose last owner this is (and whose reader it joins) dies outside the mutex.
    std::shared_ptr<WaylandPresentationFeedback> takePresentWaitObserver(const VkSwapchainKHR swapchain) {
        const std::lock_guard lock(instance_info->presentWaitObserversMutex);
        const auto found = instance_info->presentWaitObservers.find(swapchain);
        if (found == instance_info->presentWaitObservers.end()) return {};
        auto taken = std::move(found->second);
        instance_info->presentWaitObservers.erase(found);
        return taken;
    }

    // WR2: completes a present wait from the compositor's presented/discarded feedback for that present or a later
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
                // GP1: the lower ID (the application's own ID outside the on-screen gate).
                const auto result = DeferredPresent::waitForPresent(device, swapchain, presentId, timeout,
                    [&](uint64_t lowerId, uint64_t remaining) {
                        // WR2: see waitWithCompositorFeedback.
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
                        // WR2: see waitWithCompositorFeedback. The lower ID is the one GP1 names below.
                        return waitWithCompositorFeedback(swapchain, lowerId, remaining,
                            [&](uint64_t id, uint64_t wait) {
                                // GP1: the lower ID (the application's own ID outside the on-screen gate).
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

    // AL1: the application's AMD anti-lag update, limited with the frame-generation cap (anti_lag_frame_limit.hpp).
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
    // PT3: the application's past presentation timings on a swapchain whose on-screen gate is active. The driver reports the lower
    // IDs; each kept entry gets the application ID it was recorded with, and an entry with none is removed (past_presentation_ids.hpp).
    // The call goes down unchanged first: no gate, a count query, a swapchain without an owner or a failed call return its result
    // untouched. The driver overwrites each presentStageCount, so the application's stage capacities are read before the call.
    VkResult VKAPI_CALL myvkGetPastPresentationTimingEXT(VkDevice device,
            const VkPastPresentationTimingInfoEXT* info, VkPastPresentationTimingPropertiesEXT* properties) {
        static thread_local CachedLower<PFN_vkGetPastPresentationTimingEXT, VkDevice> lower;
        const auto next = lower.get(device, [&] {
            return instance_info->funcs.GetDeviceProcAddr(device, "vkGetPastPresentationTimingEXT"); });
        if (!next) return VK_ERROR_EXTENSION_NOT_PRESENT;
        // PT4: with the pacing profile, every entry the driver returns is recorded, gated or not. Without the profile this is one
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
        // PT4: the entries are copied before the rewrite, which compacts the array and moves the stages of each kept entry.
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
}

namespace {
    // Layout mirrors of VkXcbSurfaceCreateInfoKHR (vulkan_xcb.h) and VkXlibSurfaceCreateInfoKHR
    // (vulkan_xlib.h). The layer keeps the X create-info types opaque, so only the window XID is read,
    // after the lower driver accepted the create info. Both structs end with the window.
    struct XcbSurfaceCreateInfoLayout {
        VkStructureType sType;
        const void* pNext;
        VkFlags flags;
        void* connection;
        uint32_t window;
    };
    struct XlibSurfaceCreateInfoLayout {
        VkStructureType sType;
        const void* pNext;
        VkFlags flags;
        void* display;
        unsigned long window;
    };

    template <typename Layout, typename CreateInfo>
    [[nodiscard]] uint64_t x11WindowOf(const CreateInfo* createInfo) {
        return createInfo
            ? static_cast<uint64_t>(reinterpret_cast<const Layout*>(createInfo)->window)
            : 0;
    }

    void recordSurfaceOrigin(
            const VkSurfaceKHR surface,
            const SurfaceOrigin origin,
            const uint64_t x11Window = 0) {
        if (!instance_info || surface == VK_NULL_HANDLE)
            return;
        const std::lock_guard lock(instance_info->surfaceStateMutex);
        instance_info->surfaceOrigins.emplace(surface, origin);
        if (x11Window != 0)
            instance_info->surfaceX11Windows.insert_or_assign(surface, x11Window);
    }

    [[nodiscard]] SurfaceOrigin surfaceOrigin(
            const VkSurfaceKHR surface) {
        if (!instance_info)
            return SurfaceOrigin::Unknown;
        const std::lock_guard lock(instance_info->surfaceStateMutex);
        const auto origin = instance_info->surfaceOrigins.find(surface);
        return origin == instance_info->surfaceOrigins.end()
            ? SurfaceOrigin::Unknown : origin->second;
    }

    [[nodiscard]] uint64_t surfaceX11Window(
            const VkSurfaceKHR surface) {
        if (!instance_info)
            return 0;
        const std::lock_guard lock(instance_info->surfaceStateMutex);
        const auto window = instance_info->surfaceX11Windows.find(surface);
        return window == instance_info->surfaceX11Windows.end() ? 0 : window->second;
    }

    void myvkDestroySurfaceKHR(
            const VkInstance instance, const VkSurfaceKHR surface,
            const VkAllocationCallbacks* alloc) {
        if (instance_info) {
            // Destroying the application surface is an explicit terminal
            // boundary: no replacement swapchain on this surface can follow.
            // Drain the maintenance1 lifetime proof and release every deferred
            // lower swapchain before forwarding the surface destruction.
            collectRetiredSwapchainsForSurface(surface);
            dma::forget(surface);
            {
                const std::lock_guard lock(instance_info->surfaceStateMutex);
                instance_info->surfaceOrigins.erase(surface);
                instance_info->surfaceX11Windows.erase(surface);
                if (const auto feedback = instance_info->waylandPresentation.find(surface);
                        feedback != instance_info->waylandPresentation.end()) {
                    feedback->second->stop();
                    instance_info->waylandPresentation.erase(feedback);
                }
            }
        }
        const auto lower = reinterpret_cast<PFN_vkDestroySurfaceKHR>(
            layer_info->GetInstanceProcAddr(instance, "vkDestroySurfaceKHR")
        );
        if (lower)
            lower(instance, surface, alloc);
    }

    using CreateWaylandSurface = VkResult (VKAPI_PTR *)(
        VkInstance, const VkWaylandSurfaceCreateInfoKHR*,
        const VkAllocationCallbacks*, VkSurfaceKHR*
    );
    using CreateXcbSurface = VkResult (VKAPI_PTR *)(
        VkInstance, const VkXcbSurfaceCreateInfoKHR*,
        const VkAllocationCallbacks*, VkSurfaceKHR*
    );
    using CreateXlibSurface = VkResult (VKAPI_PTR *)(
        VkInstance, const VkXlibSurfaceCreateInfoKHR*,
        const VkAllocationCallbacks*, VkSurfaceKHR*
    );

    template <typename CreateSurface, typename CreateInfo>
    VkResult createSurfaceAndRecord(
            const VkInstance instance,
            const CreateInfo* createInfo,
            const VkAllocationCallbacks* alloc,
            VkSurfaceKHR* surface,
            const char* entrypoint,
            const SurfaceOrigin origin,
            const uint64_t x11Window = 0) {
        const auto lower = reinterpret_cast<CreateSurface>(
            layer_info->GetInstanceProcAddr(instance, entrypoint)
        );
        if (!lower)
            return VK_ERROR_EXTENSION_NOT_PRESENT;
        const auto result = lower(instance, createInfo, alloc, surface);
        present_diagnostics::traceVulkanSurface(layerRoleName, entrypoint, instance,
            result == VK_SUCCESS && surface ? *surface : VK_NULL_HANDLE, result);
        if (result == VK_SUCCESS && surface)
            recordSurfaceOrigin(*surface, origin, x11Window);
        return result;
    }

    VkResult myvkCreateWaylandSurfaceKHR(
            const VkInstance instance,
            const VkWaylandSurfaceCreateInfoKHR* createInfo,
            const VkAllocationCallbacks* alloc,
            VkSurfaceKHR* surface) {
        const auto result = createSurfaceAndRecord<
            CreateWaylandSurface
        >(instance, createInfo, alloc, surface, "vkCreateWaylandSurfaceKHR",
            SurfaceOrigin::Wayland);
        // Every native Wayland surface gets the observer (X6 refresh source). diagnostics only decides
        // whether its records are kept; FGVK_PACING_PROFILE_DISPLAY=0 keeps the profile but leaves the display probe out (A/B run).
        const bool diagnostics = present_diagnostics::pacingWaylandProfileEnabled() ||
            present_diagnostics::pacingDisplayProbeEnabled() || present_diagnostics::liveReadingsEnabled();
        if (result == VK_SUCCESS && createInfo && surface && instance_info) {
            try {
                if (dma::enabled() && !layer_info->root.gamescopeSession())
                    dma::remember(*surface, instance, *createInfo, layer_info->GetInstanceProcAddr);
                auto observer = WaylandPresentationFeedback::create(createInfo->display, createInfo->surface, diagnostics);
                if (observer) {
                    const std::lock_guard lock(instance_info->surfaceStateMutex);
                    instance_info->waylandPresentation.insert_or_assign(*surface, std::move(observer));
                }
            } catch (...) {} // Optional observers cannot change surface creation.
        }
        return result;
    }

    VkResult myvkCreateXcbSurfaceKHR(
            const VkInstance instance,
            const VkXcbSurfaceCreateInfoKHR* createInfo,
            const VkAllocationCallbacks* alloc,
            VkSurfaceKHR* surface) {
        return createSurfaceAndRecord<
            CreateXcbSurface
        >(instance, createInfo, alloc, surface, "vkCreateXcbSurfaceKHR",
            SurfaceOrigin::Xcb, x11WindowOf<XcbSurfaceCreateInfoLayout>(createInfo));
    }

    VkResult myvkCreateXlibSurfaceKHR(
            const VkInstance instance,
            const VkXlibSurfaceCreateInfoKHR* createInfo,
            const VkAllocationCallbacks* alloc,
            VkSurfaceKHR* surface) {
        return createSurfaceAndRecord<
            CreateXlibSurface
        >(instance, createInfo, alloc, surface, "vkCreateXlibSurfaceKHR",
            SurfaceOrigin::Xlib, x11WindowOf<XlibSurfaceCreateInfoLayout>(createInfo));
    }

    // F5 gate and creation for one context-backed swapchain. A swapchain
    // without internal images presents real frames only. The decision is
    // logged once for each swapchain created with a Frame Generation context.
    void installInternalSwapchainImages(LiveSwapchain& live, uint32_t maximum,
            const VkSwapchainCreateInfoKHR& application,
            const VkSwapchainKHR swapchain, const SwapchainInfo& swapchainInfo) {
        auto& vk = live.vk;
        const char* reason = nullptr;
        uint32_t imageCount = 0;
        std::shared_ptr<InternalSwapchainImages> images;
        try {
            auto& context = *live.context;
            const auto& profile = context.appliedProfile();
            const auto viewFormats = imageFormatListOf(application.pNext);
            const auto support = queryInternalImageSupport(
                vk, application.imageFormat, application.imageUsage,
                internalImageCreateFlags(application.flags), viewFormats);
            const InternalImageGateInput gate{
                .frameGenerationEnabled = profile.frame_generation_enabled,
                .deferredPresentQueue = static_cast<bool>(swapchainInfo.deferredPresentQueue),
                .applicationExtent = swapchainInfo.applicationExtent,
                .lowerExtent = swapchainInfo.extent,
                .applicationFormat = application.imageFormat,
                .lowerFormat = swapchainInfo.format,
                .imageArrayLayers = application.imageArrayLayers,
                .applicationFlags = application.flags,
                .applicationViewFormatCount = static_cast<uint32_t>(viewFormats.size()),
                .applicationMinImageCount = application.minImageCount,
                .lowerImageCount = static_cast<uint32_t>(swapchainInfo.images.size()),
                .formatBlitCapable = support.formatBlitCapable,
                .imageFormatSupported = support.imageFormatSupported,
            };
            reason = internalImagesIneligibleReason(gate);
            if (!reason) {
                imageCount = internalImageCount(gate.applicationMinImageCount,
                    gate.lowerImageCount, maximum);
                if (!imageCount) reason = "surface-image-limit";
            }
            if (!reason) {
                images = InternalSwapchainImages::create(vk, swapchain, application,
                    swapchainInfo.applicationExtent, swapchainInfo.images,
                    imageCount, swapchainInfo.deferredPresentQueue, swapchainInfo.computeCopies);
                if (!images) {
                    reason = "allocation-failed";
                }
            }
            if (!images)
                context.setFrameGenerationUnavailable(reason);
        } catch (const std::exception&) {
            images.reset();
            reason = "context-not-created";
        }
        if (images) {
            if (present_layout::registerImages(vk.dev(), images->images())) {
                live.images = images;
            } else {
                images.reset();
                reason = "layout-registration-failed";
                live.context->setFrameGenerationUnavailable(reason);
            }
        }
        std::cerr << "framegen-vulkan: internal swapchain images: active="
                  << (images ? 1 : 0)
                  << " reason=" << (reason ? reason : "eligible")
                  << " images=" << (images ? imageCount : 0)
                  << " lower_images=" << swapchainInfo.images.size()
                  << '\n';
    }

    VkResult createSwapchainWithFallback(
            VkDevice device,
            const VkSwapchainCreateInfoKHR* info,
            const VkAllocationCallbacks* alloc,
            VkSwapchainKHR* swapchain, bool allowNvCompute) {
        const auto& it = instance_info->devices.find(device);
        if (it == instance_info->devices.end())
            return VK_ERROR_INITIALIZATION_FAILED;

        bool triedDma = false;
        bool retryDma = false;
        VkSwapchainKHR createdSwapchain{VK_NULL_HANDLE};
        bool lowerSwapchainCreated{false};
        std::shared_ptr<LiveSwapchain> live;
        const auto rollbackCreatedSwapchain = [&]() noexcept {
            if (!lowerSwapchainCreated || createdSwapchain == VK_NULL_HANDLE)
                return;

            static_cast<void>(takePresentWaitObserver(createdSwapchain));
            ReflexPresentAttributionRegistry::erase(createdSwapchain);
            if (live && live->images)
                present_layout::unregisterImages(device, live->images->images());
            if (live && live->context) live->context->stopOnScreenProfile();
            live.reset();
            it->second.df().DestroySwapchainKHR(
                device, createdSwapchain, alloc
            );
            *swapchain = VK_NULL_HANDLE;
            lowerSwapchainCreated = false;
        };

        try {
            // `oldSwapchain` is retired for new acquisition by the lower WSI,
            // but images acquired before retirement may still be presented.
            // Keep framegen-vulkan's old context resources alive until the
            // application explicitly destroys that handle.

            // A live factor change can make the upper role request recreation
            // immediately after it observes a new profile. Force the lower
            // role past the present-path polling interval here so both split
            // layers build the replacement from the same saved revision.
            layer_info->root.update(true);
            live = std::make_shared<LiveSwapchain>(it->second, info->surface);

            // create swapchain
            VkSwapchainCreateInfoKHR newInfo = *info;
            bool ownedPresentTiming = false;
            uint32_t ownedPresentTimingTargetStage{};
            // The application already destroyed this null-old predecessor. A
            // compositor WSI needs it finalized first. Native Wayland can hand
            // off the still-associated lower swapchain if its fence is stuck.
            const uint64_t replacementWaitNs = retainedSwapchainReplacementWaitNs(
                surfaceOrigin(info->surface), layer_info->root.gamescopeSession());
            const auto retainedOldSwapchain =
                retainedSwapchainBeforeNullOldReplacement(
                    device,
                    info->surface,
                    info->oldSwapchain
                );
            const bool deferPredecessor = retainedOldSwapchain &&
                !finalizeRetiredSwapchain(*retainedOldSwapchain, replacementWaitNs);
            if (deferPredecessor && replacementWaitNs != 0)
                throw ls::vulkan_error(VK_ERROR_INITIALIZATION_FAILED,
                    "retained swapchain retirement failed before null-old replacement");

            const auto createLowerSwapchain = [&](VkSwapchainCreateInfoKHR& attemptInfo, const bool firstAttempt) {
                // Prevent collection while the lower driver takes the retained
                // handle. Passing oldSwapchain retires it even if create fails.
                std::unique_lock retirementLock(instance_info->retiredSwapchainsMutex,
                    std::defer_lock);
                if (deferPredecessor && firstAttempt) {
                    retirementLock.lock();
                    if (const auto retained = instance_info->retiredSwapchains.find(*retainedOldSwapchain);
                            retained != instance_info->retiredSwapchains.end() && !retained->second.lowerRetired) {
                        auto& old = retained->second;
                        if (!prepareLowerRetirement(old.context, old.internalImages, old.lowerRetired))
                            throw ls::vulkan_error(VK_ERROR_NATIVE_WINDOW_IN_USE_KHR,
                                "deferred presents still using the retained swapchain");
                        attemptInfo.oldSwapchain = retained->first;
                        std::cerr << "framegen-vulkan: passing retained Wayland swapchain to replacement create\n";
                    }
                }
                if (info->oldSwapchain != VK_NULL_HANDLE) {
                    if (const auto old = layer_info->root.swapchains.find(info->oldSwapchain)) {
                        const std::lock_guard lock(old->mutex);
                        if (!prepareLowerRetirement(old->context, old->images, old->lowerRetired))
                            throw ls::vulkan_error(VK_ERROR_NATIVE_WINDOW_IN_USE_KHR,
                                "deferred presents still using oldSwapchain");
                    }
                }
                return it->second.df().CreateSwapchainKHR(device, &attemptInfo, alloc, swapchain);
            };

            const auto sharingFamilies = info->imageSharingMode == VK_SHARING_MODE_CONCURRENT
                ? std::span{info->pQueueFamilyIndices, info->queueFamilyIndexCount}
                : std::span<const uint32_t>{};
            const uint32_t workFamily = it->second.queueFamilyIndex();
            const auto surfaceSupport = [&](uint32_t family) -> std::optional<bool> {
                VkBool32 supported = VK_FALSE;
                const auto query = it->second.fi().GetPhysicalDeviceSurfaceSupportKHR;
                if (!query || query(it->second.physdev(), family, info->surface, &supported) != VK_SUCCESS)
                    return std::nullopt;
                return supported != VK_FALSE;
            };
            const auto ownedQueue = instance_info->deferredPresentQueues.find(device);
            const auto queues = instance_info->incompatiblePresentQueues.find(device);
            const auto worker = ownedQueue == instance_info->deferredPresentQueues.end()
                ? nullptr : ownedQueue->second;
            const auto origin = surfaceOrigin(info->surface);
            // H3: Wine maps HDR10/PQ and scRGB to PASS_THROUGH on a native Wayland surface.
            const bool winePassThroughHdr = layer_info->root.wineProcess() &&
                origin == SurfaceOrigin::Wayland;
            const bool gamescope = layer_info->root.gamescopeSession();
            const bool outputRequested = worker && layer_info->root.workerOutputRequested() &&
                (!gamescope || computePresentEnabled()) &&
                (origin == SurfaceOrigin::Wayland || origin == SurfaceOrigin::Xcb || origin == SurfaceOrigin::Xlib);
            const auto support = outputRequested && worker->realCopyQueue
                ? surfaceSupport(worker->realCopyFamily) : std::nullopt;
            const bool supported = support.value_or(false) && computePresentEnabled();
            const auto binding = !gamescope && origin == SurfaceOrigin::Wayland && outputRequested
                ? dma::binding(info->surface) : dma::Binding::Native;
            const bool nvCompute = allowNvCompute && support == false && binding != dma::Binding::Dmabuf &&
                (gamescope ? gamescopeNvComputeEnabled() : origin == SurfaceOrigin::Wayland) &&
                nvidiaWaylandCompute(it->second.physdev(), workFamily, worker->realCopyFamily);
            const bool computeAllowed = binding != dma::Binding::Dmabuf && (supported || nvCompute);
            OutputSharing sharing;
            // Even when compute is full, a private graphics worker can present for
            // another application family if both share the lower and internal images.
            if (outputRequested && sharingFamilies.empty() &&
                    !(info->flags & ~internalImageAllowedCreateFlags())) {
                sharing.add(workFamily);
                if (queues != instance_info->incompatiblePresentQueues.end())
                    for (const auto& q : queues->second)
                        sharing.add(q.family);
            }
            const auto routingFamilies = sharing.families.size() > 1
                ? std::span<const uint32_t>{sharing.families} : sharingFamilies;
            const auto familyRoute = queues == instance_info->incompatiblePresentQueues.end()
                ? PresentFamilyRoute::Caller
                : selectPresentFamilyRoute(queues->second, routingFamilies, workFamily,
                    worker != nullptr, surfaceSupport);
            if (familyRoute == PresentFamilyRoute::Native ||
                    (familyRoute == PresentFamilyRoute::Private && worker->computeOnly() &&
                     !(computeAllowed && computeEligible(*info, newInfo, winePassThroughHdr)))) {
                if (dma::enabled()) dma::select(info->surface, false, it->second, newInfo);
                const auto result = createLowerSwapchain(newInfo, true);
                if (result == VK_SUCCESS) {
                    createdSwapchain = *swapchain;
                    lowerSwapchainCreated = true;
                    layer_info->root.swapchains.publish(createdSwapchain, live);
                    lowerSwapchainCreated = false;
                    std::clog << "framegen-vulkan: native swapchain retained for incompatible present queue\n";
                }
                return result;
            }
            // FI4b: the per-mode surface minimum needs VK_KHR_get_surface_capabilities2 and a surface maintenance1
            // extension on the instance. Both flags are ANDed over every shared instance (see InstanceInfo).
            const bool presentModeSurfaceQueries = instance_info->surfaceCapabilities2 &&
                (instance_info->surfaceMaintenance1.khr || instance_info->surfaceMaintenance1.ext);
            dma::Surface transport;
            bool computePresent = false;
            bool computeCopies = false;
            auto modification =
                layer_info->root.modifySwapchainCreateInfo(
                    it->second, newInfo, winePassThroughHdr, presentModeSurfaceQueries,
                    [&, newInfo = &newInfo]() {
                        auto driverInfo = *newInfo;
                        const bool wayland = !gamescope && dma::enabled() && origin == SurfaceOrigin::Wayland;
                        const bool dmaCompatible = wayland && outputRequested && worker->dmaCapable &&
                            familyRoute == PresentFamilyRoute::Caller && dmabufEligible(*info, driverInfo,
                                !imageFormatListOf(info->pNext).empty());
                        const bool compatible = computeEligible(*info, driverInfo, winePassThroughHdr);
                        const auto route = gamescope
                            ? gamescopeOutputRoute(support, compatible, support == false && !nvCompute &&
                                !worker->computeOnly() && surfaceSupport(workFamily) == true, nvCompute)
                            : chooseOutputRoute(computeAllowed, compatible, dmaCompatible);
                        computePresent = route == OutputRoute::Compute;
                        computeCopies = computePresent || route == OutputRoute::ComputeCopy;
                        // Leave an unused surface unclaimed until the driver accepts
                        // the concurrent swapchain. Never switch a live surface.
                        const bool canFallback = computePresent && nvCompute && dmaCompatible &&
                            binding == dma::Binding::Unbound && !info->oldSwapchain && !deferPredecessor;
                        if (wayland && !canFallback) {
                            triedDma = route == OutputRoute::Dmabuf;
                            transport = dma::select(info->surface, triedDma, it->second, driverInfo);
                            if (transport) driverInfo.surface = dma::shadow(transport);
                            else triedDma = false;
                        }
                        if (computeCopies || transport) {
                            sharing.add(workFamily);
                            sharing.add(worker->realCopyFamily);
                        }
                        if (!transport && (computeCopies || familyRoute == PresentFamilyRoute::Private))
                            sharing.apply(driverInfo);
#if defined(VK_EXT_present_timing) && defined(VK_KHR_present_id2)
                        // FI4c: the owned timing bits framegen-vulkan ORs into the request, and whether it added the timing
                        // bit (the application did not ask for it). A create ladder step can remove exactly these bits.
                        VkSwapchainCreateFlagsKHR ownedTimingFlagsAdded{};
                        bool ownedTimingAdded = false;
                        // Native surfaces negotiate their own Vulkan timing contract.
                        if (!transport && instance_info->presentTimingDevices.contains(device) &&
                                driverInfo.presentMode == VK_PRESENT_MODE_FIFO_KHR) {
                            const auto query = reinterpret_cast<PFN_vkGetPhysicalDeviceSurfaceCapabilities2KHR>(
                                layer_info->GetInstanceProcAddr(it->second.inst(),
                                    "vkGetPhysicalDeviceSurfaceCapabilities2KHR"));
                            VkSurfaceCapabilitiesPresentId2KHR ids{
                                .sType = VK_STRUCTURE_TYPE_SURFACE_CAPABILITIES_PRESENT_ID_2_KHR,
                            };
                            VkPresentTimingSurfaceCapabilitiesEXT timing{
                                .sType = VK_STRUCTURE_TYPE_PRESENT_TIMING_SURFACE_CAPABILITIES_EXT,
                                .pNext = &ids,
                            };
                            VkSurfaceCapabilities2KHR caps{
                                .sType = VK_STRUCTURE_TYPE_SURFACE_CAPABILITIES_2_KHR,
                                .pNext = &timing,
                            };
                            const VkPhysicalDeviceSurfaceInfo2KHR surface{
                                .sType = VK_STRUCTURE_TYPE_PHYSICAL_DEVICE_SURFACE_INFO_2_KHR,
                                .surface = driverInfo.surface,
                            };
                            ownedPresentTiming = query &&
                                query(it->second.physdev(), &surface, &caps) == VK_SUCCESS &&
                                OwnedPresentTiming::surfaceSupported(timing, ids);
                            if (ownedPresentTiming)
                                ownedPresentTimingTargetStage =
                                    OwnedPresentTiming::preferredTargetStage(timing.presentStageQueries);
                            if (ownedPresentTiming) {
                                ownedTimingFlagsAdded = (VK_SWAPCHAIN_CREATE_PRESENT_TIMING_BIT_EXT |
                                    VK_SWAPCHAIN_CREATE_PRESENT_ID_2_BIT_KHR) & ~newInfo->flags;
                                ownedTimingAdded = (newInfo->flags & VK_SWAPCHAIN_CREATE_PRESENT_TIMING_BIT_EXT) == 0;
                                driverInfo.flags |= VK_SWAPCHAIN_CREATE_PRESENT_TIMING_BIT_EXT |
                                    VK_SWAPCHAIN_CREATE_PRESENT_ID_2_BIT_KHR;
                            }
                        }
#endif
                        const uint32_t provisionedMinImages =
                            newInfo->minImageCount;
                        // FI4c: the create ladder. The request as built comes first. A failed create steps to the
                        // application's count, then to the application's count without the owned timing bits framegen-vulkan
                        // added. nextLowerCreateAttempt decides which steps run. Every attempt starts from driverInfo.
                        LowerCreateAttempt attempt = LowerCreateAttempt::AsBuilt;
                        VkSwapchainCreateInfoKHR attemptInfo = driverInfo;
                        VkResult firstResult = VK_SUCCESS;
                        VkResult res = VK_SUCCESS;
                        for (;;) {
                            const bool attemptOwnedTiming = ownedPresentTiming &&
                                attempt != LowerCreateAttempt::ApplicationCountWithoutOwnedTiming;
                            res = createLowerSwapchain(attemptInfo, attempt == LowerCreateAttempt::AsBuilt);
                            present_diagnostics::traceVulkanSetup(layerRoleName, *info, attemptInfo,
                                res, res == VK_SUCCESS ? *swapchain : VK_NULL_HANDLE, device);
                            if (attempt == LowerCreateAttempt::AsBuilt)
                                firstResult = res;
                            // The final flags of this attempt. The request line above prints before the owned timing decision.
                            std::cerr << "framegen-vulkan: lower swapchain create: step=" << lowerCreateAttemptName(attempt)
                                      << " owned_present_timing=" << (attemptOwnedTiming ? 1 : 0)
                                      << " flags=0x" << std::hex << attemptInfo.flags << std::dec
                                      << " min_images=" << attemptInfo.minImageCount
                                      << " result=" << static_cast<int>(res) << '\n';
                            if (attempt != LowerCreateAttempt::AsBuilt)
                                std::cerr << "framegen-vulkan: swapchain creation retry: requested="
                                          << provisionedMinImages << " retried=" << info->minImageCount
                                          << " first_result=" << static_cast<int>(firstResult)
                                          << " result=" << static_cast<int>(res)
                                          << " step=" << lowerCreateAttemptName(attempt) << '\n';
                            const auto next = nextLowerCreateAttempt(attempt, res, info->minImageCount,
                                provisionedMinImages, ownedTimingAdded, attemptInfo.oldSwapchain);
                            if (!next)
                                break;
                            attempt = *next;
                            attemptInfo = driverInfo;
                            attemptInfo.minImageCount = info->minImageCount;
                            if (attempt == LowerCreateAttempt::ApplicationCountWithoutOwnedTiming)
                                attemptInfo.flags &= ~ownedTimingFlagsAdded;
                            *swapchain = VK_NULL_HANDLE;
                        }
                        if (res != VK_SUCCESS) {
                            retryDma = canFallback && retryWithDmabuf(res, attemptInfo.oldSwapchain);
                            throw ls::vulkan_error(
                                res, "vkCreateSwapchainKHR() failed"
                            );
                        }
                        if (attempt != LowerCreateAttempt::AsBuilt) {
                            newInfo->minImageCount = attemptInfo.minImageCount;
                        }
                        if (attempt == LowerCreateAttempt::ApplicationCountWithoutOwnedTiming) {
                            // FI4c: from here on this swapchain behaves as one that never had owned present timing.
                            ownedPresentTiming = false;
                            ownedPresentTimingTargetStage = {};
                        }
                        createdSwapchain = *swapchain;
                        lowerSwapchainCreated = true;
                        if (canFallback) dma::select(info->surface, false, it->second, driverInfo);
                    }
                );
            // get all swapchain images
            uint32_t imageCount{};
            auto res = it->second.df().GetSwapchainImagesKHR(device, *swapchain,
                &imageCount, VK_NULL_HANDLE);
            if (res != VK_SUCCESS)
                throw ls::vulkan_error(res, "vkGetSwapchainImagesKHR() failed");
            if (imageCount == 0)
                throw ls::vulkan_error(
                    VK_ERROR_INITIALIZATION_FAILED,
                    "vkGetSwapchainImagesKHR() returned no images"
                );

            std::vector<VkImage> swapchainImages(imageCount);
            res = it->second.df().GetSwapchainImagesKHR(device, *swapchain,
                &imageCount, swapchainImages.data());
            if (res != VK_SUCCESS)
                throw ls::vulkan_error(res, "vkGetSwapchainImagesKHR() failed");

            std::shared_ptr<WaylandPresentationFeedback> waylandPresentation;
            {
                const std::lock_guard lock(instance_info->surfaceStateMutex);
                const auto observer = instance_info->waylandPresentation.find(info->surface);
                if (observer != instance_info->waylandPresentation.end()) waylandPresentation = observer->second;
            }
            // WR1: keeps the socket read after our last present; NVIDIA's present wait needs a reader.
            const bool waylandReaderStarted = waylandPresentation && waylandPresentation->startReader();
            // WR2: a started reader completes this swapchain's present waits from the compositor's feedback.
            // Inserted before the move below; the failure path erases it.
            if (waylandReaderStarted) {
                const std::lock_guard lock(instance_info->presentWaitObserversMutex);
                instance_info->presentWaitObservers.insert_or_assign(*swapchain, waylandPresentation);
            }
            if (transport) {
                if (!waylandReaderStarted) throw ls::error("DMA-BUF requires presentation feedback");
                dma::create(transport, it->second, *swapchain, newInfo.imageFormat,
                    newInfo.imageExtent, swapchainImages, ownedQueue->second->realCopyQueue);
            }
            // A compute-only worker cannot service ordinary graphics WSI.
            // Keep the original synchronous route if graphics has no spare queue.
            const auto selected = worker && worker->computeOnly() && !computePresent && !transport
                ? nullptr : worker;
            std::cerr << "framegen-vulkan: output route=" << (transport ? "dmabuf" :
                computePresent ? "compute-wsi" : computeCopies ? "compute-copy-graphics-wsi" : "graphics-wsi")
                << " generation_family=" << live->vk.queueFamilyIndex() << '\n';
            if (computePresent && nvCompute)
                std::cerr << "framegen-vulkan: NVIDIA " << (gamescope ? "Gamescope" : "Wayland")
                          << " compute presentation without advertised support "
                             "(VUID-vkQueuePresentKHR-pSwapchains-01292), set "
                          << (gamescope ? "FGVK_GAMESCOPE_NV_COMPUTE" : "FGVK_COMPUTE_PRESENT") << "=0 to disable\n";
            const SwapchainInfo swapchainInfo{
                .images = std::move(swapchainImages),
                .surface = info->surface,
                .surfaceOrigin = surfaceOrigin(info->surface),
                .x11Window = surfaceX11Window(info->surface),
                .winePassThroughHdr = winePassThroughHdr,
                .waylandPresentation = std::move(waylandPresentation),
                .deferredPresentQueue = selected,
                .externalOutput = bool(transport),
                .computeCopies = computeCopies || bool(transport),
                .gamescope = gamescope,
                .outputQueue = transport || computePresent ? selected->realCopyQueue : VK_NULL_HANDLE,
                .commitLeadUs = dma::commitLeadUs(transport),
                .alternatePresentFamily = familyRoute == PresentFamilyRoute::Private,
                .ownedPresentTiming = ownedPresentTiming,
                .presentMetering = !transport && instance_info->presentMeteringDevices.contains(device),
                .applicationPresentTiming = instance_info->applicationTimingDevices.contains(device),
#if defined(VK_EXT_present_timing) && defined(VK_KHR_present_id2)
                // The forwarded create flags are driverInfo inside the create
                // lambda: framegen-vulkan's owned timing bit (ownedPresentTiming) or the
                // application's own bit in newInfo.
                .applicationSwapchainTiming = instance_info->applicationTimingDevices.contains(device) &&
                    (ownedPresentTiming || (newInfo.flags & VK_SWAPCHAIN_CREATE_PRESENT_TIMING_BIT_EXT) != 0),
#if defined(VK_KHR_present_wait2)
                // This refresh probe polls the lower driver. DMA-BUF IDs exist only
                // on the real surface, where Wayland already supplies the refresh
                // and completes application waits via waitWithCompositorFeedback.
                .applicationPresentFeedback = !transport && instance_info->presentFeedbackDevices.contains(device) &&
                    (newInfo.flags & VK_SWAPCHAIN_CREATE_PRESENT_ID_2_BIT_KHR) != 0 &&
                    (newInfo.flags & VK_SWAPCHAIN_CREATE_PRESENT_WAIT_2_BIT_KHR) != 0,
#endif
#endif
                .copyTimestampCalibration = instance_info->copyCalibrationDevices.contains(device),
                .ownedPresentTimingTargetStage = ownedPresentTimingTargetStage,
                .format = newInfo.imageFormat,
                .colorSpace = newInfo.imageColorSpace,
                .requestedMinImageCount = info->minImageCount,
                .provisionedMinImageCount = newInfo.minImageCount,
                .applicationOldSwapchainProvided =
                    info->oldSwapchain != VK_NULL_HANDLE,
                .applicationExtent = modification.applicationExtent,
                .extent = newInfo.imageExtent,
                .incomingPresentMode = info->presentMode,
                .presentMode = newInfo.presentMode,
                .privateOrderedTransport =
                    modification.privateOrderedTransport,
                .replacement = swapchainCreateIsReplacement(
                    newInfo.oldSwapchain, retainedOldSwapchain.has_value()
                ),
            };

            // An enabled implicit layer can run in a process that does not
            // match a configured game profile (launchers and helper processes
            // are common examples). Keep that process on its original Vulkan
            // presentation path without attempting to construct framegen-vulkan's
            // optional backend.
            if (!layer_info->root.active()) {
                if (transport) throw ls::error("DMA-BUF requires a managed swapchain");
                layer_info->root.swapchains.publish(*swapchain, live);
                lowerSwapchainCreated = false;
                return res;
            }

            // Creating interpolation resources is optional. If the game's
            // lower swapchain is valid but framegen-vulkan's private backend cannot start
            // (for example an unavailable DLL or unsupported private-device
            // capability), retain the real-frame presentation path instead of
            // turning an engine failure into a game startup failure.
            try {
                layer_info->root.createSwapchainContext(
                    *live, swapchainInfo,
                    instance_info->presentRetirementDevices.contains(device)
                );
            } catch (const std::exception& e) {
                if (transport) throw;
                layer_info->root.swapchains.publish(*swapchain, live);
                lowerSwapchainCreated = false;
                std::cerr << "framegen-vulkan: frame-generation context initialization "
                             "failed; native presentation retained:\n"
                          << "- " << e.what() << '\n';
                return res;
            }

#if defined(VK_KHR_present_wait2) && defined(VK_KHR_present_id2)
            // GP1: the gamescope on-screen gate, decided once per lower swapchain from the application's own
            // create flags. Owned present timing already adds a VkPresentId2KHR node of its own, so that
            // case stays unavailable until its ID is owned too (see the GP1 report).
            {
                const auto nextWaitForPresent2 = reinterpret_cast<PFN_vkWaitForPresent2KHR>(
                    instance_info->funcs.GetDeviceProcAddr(device, "vkWaitForPresent2KHR"));
                const bool profiling = present_diagnostics::pacingProfileEnabled();
                // The session kind: a gamescope session first, else an X11 surface (Xwayland or plain X11).
                // Native Wayland surfaces outside gamescope have no kind and never take the watcher.
                const auto origin = surfaceOrigin(info->surface);
                const OnScreenKind kind = layer_info->root.gamescopeSession() ? OnScreenKind::Gamescope
                    : origin == SurfaceOrigin::Xlib || origin == SurfaceOrigin::Xcb ? OnScreenKind::X11
                    : OnScreenKind::None;
                auto gate = onScreenGate(profiling, kind,
                    (newInfo.flags & VK_SWAPCHAIN_CREATE_PRESENT_ID_2_BIT_KHR) != 0,
                    (newInfo.flags & VK_SWAPCHAIN_CREATE_PRESENT_WAIT_2_BIT_KHR) != 0,
                    nextWaitForPresent2 != nullptr);
                if (gate.active && ownedPresentTiming) gate = {false, "owned-present-timing", kind};
                if (gate.active) {
                    try {
                        live->context->startOnScreenProfile(device, *swapchain, nextWaitForPresent2);
                    } catch (const std::exception& e) {
                        gate = {false, "watcher-thread", kind};
                        std::cerr << "framegen-vulkan: gamescope on-screen watcher could not start: "
                                  << e.what() << '\n';
                    }
                }
                if (profiling) {
                    std::clog << "framegen-vulkan: gamescope on-screen profile: state=";
                    if (gate.active)
                        std::clog << "active";
                    else
                        std::clog << "unavailable reason=" << gate.reason;
                    if (kind != OnScreenKind::None)
                        std::clog << " kind=" << onScreenKindName(kind);
                    std::clog << '\n';
                }
            }
#endif
            if (swapchainInfo.alternatePresentFamily && selected && !selected->computeOnly())
                live->alternateQueue = selected;
            auto application = *info;
            if (swapchainInfo.computeCopies || swapchainInfo.alternatePresentFamily)
                sharing.apply(application);
            installInternalSwapchainImages(*live, modification.applicationMaxImageCount, application, *swapchain,
                swapchainInfo);

            if (transport && !live->images) throw ls::error("DMA-BUF requires internal game images");
            if (present_diagnostics::pacingProfileEnabled() && origin == SurfaceOrigin::Wayland) {
                std::ostringstream line;
                line << "framegen-vulkan: present diagnostics: operation=dmabuf-output swapchain=" << *swapchain
                     << " active=" << bool(transport) << " compute=" << swapchainInfo.outputQueue
                     << " format=" << info->imageFormat << " colorspace=" << info->imageColorSpace
                     << " width=" << info->imageExtent.width << " height=" << info->imageExtent.height
                     << " images=" << swapchainInfo.images.size() << '\n';
                present_diagnostics::writePacingProfileRecords(line.str());
            }
            // RA1: the Reflex attribution entry of this managed swapchain (native paths have none).
            static_cast<void>(ReflexPresentAttributionRegistry::get(*swapchain));
            layer_info->root.swapchains.publish(*swapchain, live);

            lowerSwapchainCreated = false;
            return res;
        } catch (const ls::vulkan_error& e) {
            rollbackCreatedSwapchain();
            if (retryDma) {
                std::cerr << "framegen-vulkan: NVIDIA compute swapchain rejected, trying DMA-BUF: " << e.what() << '\n';
                return createSwapchainWithFallback(device, info, alloc, swapchain, false);
            }
            if (triedDma && !info->oldSwapchain && dma::fallback(info->surface)) {
                std::cerr << "framegen-vulkan: DMA-BUF unavailable, retrying Vulkan WSI: " << e.what() << '\n';
                return createSwapchainWithFallback(device, info, alloc, swapchain, false);
            }
            std::cerr << "framegen-vulkan: swapchain creation failed:\n";
            std::cerr << "- " << e.what() << '\n';
            return e.error();
        } catch (const std::exception& e) {
            rollbackCreatedSwapchain();
            if (triedDma && !info->oldSwapchain && dma::fallback(info->surface)) {
                std::cerr << "framegen-vulkan: DMA-BUF unavailable, retrying Vulkan WSI: " << e.what() << '\n';
                return createSwapchainWithFallback(device, info, alloc, swapchain, false);
            }
            std::cerr << "framegen-vulkan: swapchain creation failed:\n";
            std::cerr << "- " << e.what() << '\n';
            return VK_ERROR_INITIALIZATION_FAILED;
        }
    }

    VkResult myvkCreateSwapchainKHR(VkDevice device, const VkSwapchainCreateInfoKHR* info,
            const VkAllocationCallbacks* alloc, VkSwapchainKHR* swapchain) {
        return createSwapchainWithFallback(device, info, alloc, swapchain, true);
    }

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
        // D7: the stall probe's present clock. Only the pacing profile stores it.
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
                // X3: nothing in this batch is presented, so each application present fence is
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
            // X3: the swapchain's context once it is known, and whether this swapchain took the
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

            // X3: a present whose application chain never reached a lower present or the deferred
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
            // X3: the waits are consumed on the private queue, so the fence follows them there.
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

    // Lower result-count semantics for the private image set: a null array
    // reports the count; a short array receives a prefix and VK_INCOMPLETE.
    VkResult reportInternalSwapchainImages(std::span<const VkImage> source,
            uint32_t* count, VkImage* images) {
        if (!count) return VK_ERROR_INITIALIZATION_FAILED;
        if (!images) {
            *count = static_cast<uint32_t>(source.size());
            return VK_SUCCESS;
        }
        const size_t copied = std::min<size_t>(*count, source.size());
        std::copy_n(source.begin(), copied, images);
        *count = static_cast<uint32_t>(copied);
        return copied < source.size() ? VK_INCOMPLETE : VK_SUCCESS;
    }

    VkResult myvkGetSwapchainImagesKHRBody(VkDevice device, VkSwapchainKHR swapchain,
            uint32_t* count, VkImage* images);
    VkResult myvkGetSwapchainImagesKHR(VkDevice device, VkSwapchainKHR swapchain,
            uint32_t* count, VkImage* images) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::GetSwapchainImages);
        return span.returned(myvkGetSwapchainImagesKHRBody(device, swapchain, count, images));
    }
    VkResult myvkGetSwapchainImagesKHRBody(VkDevice device, VkSwapchainKHR swapchain,
            uint32_t* count, VkImage* images) {
        if (!instance_info) return VK_ERROR_INITIALIZATION_FAILED;
        if (const auto internal = internalImagesFor(swapchain))
            return reportInternalSwapchainImages(internal->images(), count, images);
        const auto lower = reinterpret_cast<PFN_vkGetSwapchainImagesKHR>(
            instance_info->funcs.GetDeviceProcAddr(device, "vkGetSwapchainImagesKHR"));
        if (!lower) return VK_ERROR_EXTENSION_NOT_PRESENT;
        return lower(device, swapchain, count, images);
    }

#if defined(VK_KHR_swapchain_maintenance1) || defined(VK_EXT_swapchain_maintenance1)
    // Shared by both spellings, which use the same info struct layout.
    VkResult releaseSwapchainImagesCommon(VkDevice device,
            const VkReleaseSwapchainImagesInfoKHR* info, const char* name) {
        if (!instance_info || !info) return VK_ERROR_INITIALIZATION_FAILED;
        if (auto internal = internalImagesFor(info->swapchain)) {
            return internal->releaseApplicationImages(std::span<const uint32_t>(
                info->pImageIndices, info->imageIndexCount));
        }
        const auto lower = reinterpret_cast<PFN_vkReleaseSwapchainImagesKHR>(
            instance_info->funcs.GetDeviceProcAddr(device, name));
        if (!lower) return VK_ERROR_EXTENSION_NOT_PRESENT;
        return lower(device, info);
    }
#endif

#if defined(VK_KHR_swapchain_maintenance1)
    VkResult myvkReleaseSwapchainImagesKHRBody(VkDevice device,
            const VkReleaseSwapchainImagesInfoKHR* info);
    VkResult myvkReleaseSwapchainImagesKHR(VkDevice device,
            const VkReleaseSwapchainImagesInfoKHR* info) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::ReleaseSwapchainImages);
        return span.returned(myvkReleaseSwapchainImagesKHRBody(device, info));
    }
    VkResult myvkReleaseSwapchainImagesKHRBody(VkDevice device,
            const VkReleaseSwapchainImagesInfoKHR* info) {
        return releaseSwapchainImagesCommon(device, info, "vkReleaseSwapchainImagesKHR");
    }
#endif

#if defined(VK_EXT_swapchain_maintenance1)
    VkResult myvkReleaseSwapchainImagesEXTBody(VkDevice device,
            const VkReleaseSwapchainImagesInfoEXT* info);
    VkResult myvkReleaseSwapchainImagesEXT(VkDevice device,
            const VkReleaseSwapchainImagesInfoEXT* info) {
        present_diagnostics::LayerCallSpan span(present_diagnostics::LayerCall::ReleaseSwapchainImages);
        return span.returned(myvkReleaseSwapchainImagesEXTBody(device, info));
    }
    VkResult myvkReleaseSwapchainImagesEXTBody(VkDevice device,
            const VkReleaseSwapchainImagesInfoEXT* info) {
        return releaseSwapchainImagesCommon(device, info, "vkReleaseSwapchainImagesEXT");
    }
#endif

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
                // C1: a native Wayland lower swapchain must not outlive the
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
                        // GP1: the on-screen watcher is joined before the lower swapchain is destroyed.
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
        // GP1: the on-screen watcher is joined before the lower swapchain is destroyed.
        if (context) context->stopOnScreenProfile();
        context.reset();
        if (internalImages)
            static_cast<void>(internalImages->waitForRejectedRealRelease(2'000'000'000ULL));
        it->second.df().DestroySwapchainKHR(device, swapchain, alloc);
    }
}

namespace {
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

/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include "fgvk-common/helpers/pointers.hpp"
#include "fgvk-common/vulkan/vulkan.hpp"
#include "instance.hpp"
#include "swapchain/dmabuf_policy.hpp"
#include "swapchain/internal_images.hpp"
#include "swapchain/private_present_queue.hpp"
#include "swapchain/swapchain.hpp"
#include "wayland_presentation_feedback.hpp"

#include <atomic>
#include <chrono>
#include <cstdint>
#include <cstring>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <unordered_map>
#include <unordered_set>
#include <utility>
#include <vector>
#include <vulkan/vulkan_core.h>
#include <vulkan/vulkan_wayland.h>

// X11 create-info types remain opaque. Native Wayland handles are borrowed.
struct VkXcbSurfaceCreateInfoKHR;
struct VkXlibSurfaceCreateInfoKHR;

namespace fgvk::layer::entry {
    // global layer info initialized at layer negotiation
    struct LayerInfo {
        std::unordered_map<std::string, PFN_vkVoidFunction> map; //!< function pointer override map
        PFN_vkGetInstanceProcAddr GetInstanceProcAddr;

        Root root;
        // Freeze the advertised queue counts across live profile changes.
        const bool reserveAmdCompute = root.frameGenerationInteropProvisioned() &&
            root.workerOutputRequested() && computePresentEnabled();
    };
    extern LayerInfo* layer_info; // NOLINT (global variable)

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
        std::unordered_map<VkSurfaceKHR, uint64_t> surfaceX11Windows; // Window XID of Xlib/XCB surfaces
        std::unordered_map<VkSurfaceKHR, std::shared_ptr<WaylandPresentationFeedback>> waylandPresentation;
        // The Wayland observer of each swapchain whose reader started, which completes its present waits from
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
    };
    extern InstanceInfo* instance_info; // NOLINT (global variable)

    bool initializeLayerInfo();
    extern std::atomic<uint64_t> deviceDispatchEpoch;

    // entrypoint.cpp
    std::shared_ptr<InternalSwapchainImages> internalImagesFor(VkSwapchainKHR swapchain);
    std::shared_ptr<WaylandPresentationFeedback> takePresentWaitObserver(const VkSwapchainKHR swapchain);

    // device.cpp
    VkResult myvkCreateDevice(
            VkPhysicalDevice physdev,
            const VkDeviceCreateInfo* info,
            const VkAllocationCallbacks* alloc,
            VkDevice* device);
    void drainDeferredDevice(VkDevice device, bool retainOverlap = false);
    VkResult myvkDeviceWaitIdle(VkDevice device);
    VkResult myvkQueueWaitIdle(VkQueue queue);
    void myvkDestroyDevice(VkDevice device, const VkAllocationCallbacks* alloc);

    // surface.cpp
    bool nvidiaWaylandCompute(VkPhysicalDevice physical, uint32_t graphics, uint32_t compute);
#if defined(FGVK_WAYLAND_DMABUF) && defined(VK_EXT_present_timing)
    VkResult VKAPI_CALL myvkGetPhysicalDeviceSurfaceCapabilities2KHR(VkPhysicalDevice physical,
            const VkPhysicalDeviceSurfaceInfo2KHR* info, VkSurfaceCapabilities2KHR* caps);
#endif
    VkResult VKAPI_CALL myvkGetPhysicalDeviceSurfaceFormatsKHR(VkPhysicalDevice physicalDevice,
            VkSurfaceKHR surface, uint32_t* pSurfaceFormatCount, VkSurfaceFormatKHR* pSurfaceFormats);
    VkResult VKAPI_CALL myvkGetPhysicalDeviceSurfaceFormats2KHR(VkPhysicalDevice physicalDevice,
            const VkPhysicalDeviceSurfaceInfo2KHR* surfaceInfo, uint32_t* pSurfaceFormatCount,
            VkSurfaceFormat2KHR* pSurfaceFormats);
    [[nodiscard]] SurfaceOrigin surfaceOrigin(
            const VkSurfaceKHR surface);
    [[nodiscard]] uint64_t surfaceX11Window(
            const VkSurfaceKHR surface);
    void myvkDestroySurfaceKHR(
            const VkInstance instance, const VkSurfaceKHR surface,
            const VkAllocationCallbacks* alloc);
    VkResult myvkCreateWaylandSurfaceKHR(
            const VkInstance instance,
            const VkWaylandSurfaceCreateInfoKHR* createInfo,
            const VkAllocationCallbacks* alloc,
            VkSurfaceKHR* surface);
    VkResult myvkCreateXcbSurfaceKHR(
            const VkInstance instance,
            const VkXcbSurfaceCreateInfoKHR* createInfo,
            const VkAllocationCallbacks* alloc,
            VkSurfaceKHR* surface);
    VkResult myvkCreateXlibSurfaceKHR(
            const VkInstance instance,
            const VkXlibSurfaceCreateInfoKHR* createInfo,
            const VkAllocationCallbacks* alloc,
            VkSurfaceKHR* surface);

    // retirement.cpp
    bool finalizeRetiredSwapchain(
            const VkSwapchainKHR swapchain, const uint64_t timeoutNs);
    void collectRetiredSwapchains(
            const VkDevice device, const uint64_t timeoutNs);
    void collectRetiredSwapchainsAfterPresent(
            const VkQueue queue, const VkPresentInfoKHR& presentInfo);
    std::optional<VkSwapchainKHR>
    retainedSwapchainBeforeNullOldReplacement(
            const VkDevice device, const VkSurfaceKHR surface,
            const VkSwapchainKHR requestedOldSwapchain);
    void forceFinalizeRetiredSwapchains(const VkDevice device);
    void collectRetiredSwapchainsForSurface(const VkSurfaceKHR surface);
    void myvkDestroySwapchainKHR(
            VkDevice device,
            VkSwapchainKHR swapchain,
            const VkAllocationCallbacks* alloc);

    // swapchain.cpp
    VkResult myvkCreateSwapchainKHR(VkDevice device, const VkSwapchainCreateInfoKHR* info,
            const VkAllocationCallbacks* alloc, VkSwapchainKHR* swapchain);
    VkResult myvkGetSwapchainImagesKHR(VkDevice device, VkSwapchainKHR swapchain,
            uint32_t* count, VkImage* images);
#if defined(VK_KHR_swapchain_maintenance1)
    VkResult myvkReleaseSwapchainImagesKHR(VkDevice device,
            const VkReleaseSwapchainImagesInfoKHR* info);
#endif
#if defined(VK_EXT_swapchain_maintenance1)
    VkResult myvkReleaseSwapchainImagesEXT(VkDevice device,
            const VkReleaseSwapchainImagesInfoEXT* info);
#endif

    // present.cpp
    VkResult myvkQueuePresentKHR(VkQueue queue, const VkPresentInfoKHR* info);
    VkResult myvkAcquireNextImageKHR(
            VkDevice device, VkSwapchainKHR swapchain, uint64_t timeout,
            VkSemaphore semaphore, VkFence fence, uint32_t* imageIndex);
    VkResult myvkAcquireNextImage2KHR(VkDevice device,
            const VkAcquireNextImageInfoKHR* info, uint32_t* imageIndex);
}

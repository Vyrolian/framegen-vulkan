/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "entry/state.hpp"
#include "dma_output.hpp"
#include "layer_role.hpp"
#include "pnext_chain.hpp"
#include "present_diagnostics.hpp"
#include "surface_formats.hpp"
#include "swapchain/retirement.hpp"

#include <algorithm>
#include <iostream>
#include <sstream>
#include <string_view>

namespace fgvk::layer::entry {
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
}

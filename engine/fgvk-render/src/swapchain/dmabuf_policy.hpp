/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once
#include "pnext_chain.hpp"
#include "swapchain/internal_images.hpp"
#include <cstdlib>
#include <optional>
#include <string_view>

namespace fgvk::layer {
    inline bool computePresentEnabled() {
        const auto* value = std::getenv("FGVK_COMPUTE_PRESENT");
        return !value || std::string_view(value) != "0";
    }

    enum class OutputRoute { Graphics, Compute, ComputeCopy, Dmabuf };

    constexpr bool packedTenBit(VkFormat format) noexcept {
        return format == VK_FORMAT_A2B10G10R10_UNORM_PACK32 || format == VK_FORMAT_A2R10G10B10_UNORM_PACK32;
    }

    // Scratch stores the final output bytes, including already packed PQ.
    constexpr VkDeviceSize outputTexelBytes(VkFormat format) noexcept {
        if (format == VK_FORMAT_R16G16B16A16_SFLOAT) return 8;
        if (format == VK_FORMAT_R8G8B8A8_UNORM || format == VK_FORMAT_B8G8R8A8_UNORM || packedTenBit(format))
            return 4;
        return 0;
    }

    constexpr bool computeSurfaceFormat(VkFormat format, VkColorSpaceKHR space, bool winePassThroughHdr) noexcept {
        if (format == VK_FORMAT_R8G8B8A8_UNORM || format == VK_FORMAT_B8G8R8A8_UNORM)
            return space == VK_COLOR_SPACE_SRGB_NONLINEAR_KHR;
        const bool wine = winePassThroughHdr && space == VK_COLOR_SPACE_PASS_THROUGH_EXT;
        if (packedTenBit(format)) return wine || space == VK_COLOR_SPACE_HDR10_ST2084_EXT;
        return format == VK_FORMAT_R16G16B16A16_SFLOAT &&
            (wine || space == VK_COLOR_SPACE_EXTENDED_SRGB_LINEAR_EXT);
    }

    // Byte copies cannot convert formats. Stage conversions on graphics
    // before the deadline, keeping the worker transfer format-identical.
    enum class GeneratedTransfer { Graphics, Direct, Convert };

    constexpr GeneratedTransfer generatedTransfer(VkFormat exchange, VkFormat output,
            bool stageBgra, bool attached, size_t generatedFrames) noexcept {
        if (!attached || generatedFrames != 1) return GeneratedTransfer::Graphics;
        if (exchange == VK_FORMAT_R16G16B16A16_SFLOAT && packedTenBit(output))
            return GeneratedTransfer::Convert;
        if (exchange == VK_FORMAT_R8G8B8A8_UNORM && stageBgra && output == VK_FORMAT_B8G8R8A8_UNORM)
            return GeneratedTransfer::Convert;
        if (exchange == output && (exchange == VK_FORMAT_R8G8B8A8_UNORM || exchange == VK_FORMAT_R16G16B16A16_SFLOAT))
            return GeneratedTransfer::Direct;
        return GeneratedTransfer::Graphics;
    }

    // The 64-bit NVIDIA driver completed direct Wayland presents on
    // family 2 despite reporting VK_FALSE. This exception violates VUID
    // vkQueuePresentKHR-pSwapchains-01292. Never change the public query.
    constexpr bool nvidiaWaylandDriver(uint32_t vendor, VkDriverId driver, uint32_t graphics,
                                       uint32_t compute) {
        return sizeof(void*) == 8 && vendor == 0x10de && driver == VK_DRIVER_ID_NVIDIA_PROPRIETARY &&
            graphics == 0 && compute == 2;
    }

    constexpr bool retryWithDmabuf(VkResult result, VkSwapchainKHR predecessor) {
        return !predecessor && (result == VK_ERROR_INITIALIZATION_FAILED ||
            result == VK_ERROR_FORMAT_NOT_SUPPORTED || result == VK_ERROR_FEATURE_NOT_PRESENT);
    }

    // Gamescope WSI can also expose a Wayland-backed surface to X11 games.
    // The NVIDIA exception is a separate choice from using compute for copies.
    inline bool gamescopeNvComputeEnabled() {
        const auto* enabled = std::getenv("ENABLE_GAMESCOPE_WSI");
        const auto* disabled = std::getenv("DISABLE_GAMESCOPE_WSI");
        const auto* value = std::getenv("FGVK_GAMESCOPE_NV_COMPUTE");
        return enabled && std::string_view(enabled) == "1" &&
            (!disabled || std::string_view(disabled) != "1") &&
            (!value || std::string_view(value) != "0");
    }

    constexpr OutputRoute gamescopeOutputRoute(std::optional<bool> computeSupport,
            bool compatible, bool privateGraphicsPresent, bool nvOverride) noexcept {
        if (!compatible || !computeSupport.has_value()) return OutputRoute::Graphics;
        if (*computeSupport || nvOverride) return OutputRoute::Compute;
        return privateGraphicsPresent ? OutputRoute::ComputeCopy : OutputRoute::Graphics;
    }

    constexpr OutputRoute chooseOutputRoute(bool computeAllowed, bool computeCompatible, bool dmaCompatible) {
        if (computeAllowed && computeCompatible) return OutputRoute::Compute;
        return dmaCompatible ? OutputRoute::Dmabuf : OutputRoute::Graphics;
    }

    inline bool computeEligible(const VkSwapchainCreateInfoKHR& app, const VkSwapchainCreateInfoKHR& lower,
            bool winePassThroughHdr = false) {
        return app.imageSharingMode == VK_SHARING_MODE_EXCLUSIVE &&
            lower.imageSharingMode == VK_SHARING_MODE_EXCLUSIVE && app.imageArrayLayers == 1 &&
            app.imageColorSpace == lower.imageColorSpace && app.imageExtent.width && app.imageExtent.height &&
            !(app.flags & ~internalImageAllowedCreateFlags()) &&
            computeSurfaceFormat(app.imageFormat, app.imageColorSpace, winePassThroughHdr) &&
            app.imageFormat == lower.imageFormat &&
            app.imageExtent.width == lower.imageExtent.width && app.imageExtent.height == lower.imageExtent.height &&
            (lower.imageUsage & VK_IMAGE_USAGE_TRANSFER_DST_BIT);
    }

#if defined(VK_EXT_present_timing)
    // DXVK selects optional timing stages before picking a present mode. A
    // shadow swapchain cannot provide timing reports for Wayland commits.
    // Negotiate before creation, leaving present IDs, waits and the rest of
    // the driver's chain intact. Explicit timing swapchains still use WSI.
    inline bool negotiateDmabufTiming(const VkPhysicalDeviceSurfaceInfo2KHR& info,
            VkSurfaceCapabilities2KHR& caps) noexcept {
#if defined(VK_EXT_surface_maintenance1)
        for (const void* in = info.pNext; in;) {
            const auto header = pNextHeader(in);
            if (header.sType == VK_STRUCTURE_TYPE_SURFACE_PRESENT_MODE_EXT &&
                    static_cast<const VkSurfacePresentModeEXT*>(in)->presentMode != VK_PRESENT_MODE_IMMEDIATE_KHR)
                return false;
            in = header.pNext;
        }
#else
        (void)info;
#endif
        for (void* out = caps.pNext; out;) {
            const auto header = pNextHeader(out);
            if (header.sType != VK_STRUCTURE_TYPE_PRESENT_TIMING_SURFACE_CAPABILITIES_EXT) {
                // The shared header reader preserves constness for input chains.
                // This chain belongs to the mutable capabilities result.
                out = const_cast<void*>(header.pNext);
                continue;
            }
            auto& timing = *static_cast<VkPresentTimingSurfaceCapabilitiesEXT*>(out);
            timing.presentTimingSupported = VK_FALSE;
            timing.presentAtAbsoluteTimeSupported = VK_FALSE;
            timing.presentAtRelativeTimeSupported = VK_FALSE;
            timing.presentStageQueries = 0;
            return true;
        }
        return false;
    }
#endif

    // A direct Wayland commit cannot implement Vulkan FIFO, HDR metadata,
    // composited alpha, presentation timing or transforms on the game's behalf.
    inline bool dmabufEligible(const VkSwapchainCreateInfoKHR& app,
            const VkSwapchainCreateInfoKHR& lower, bool hasViews) noexcept {
        if (app.imageFormat != VK_FORMAT_R8G8B8A8_UNORM && app.imageFormat != VK_FORMAT_B8G8R8A8_UNORM)
            return false;
        if ((app.flags & ~internalImageAllowedCreateFlags()) != 0 ||
                ((app.flags & VK_SWAPCHAIN_CREATE_MUTABLE_FORMAT_BIT_KHR) && !hasViews))
            return false;
#if defined(VK_EXT_present_timing)
        if (app.flags & VK_SWAPCHAIN_CREATE_PRESENT_TIMING_BIT_EXT) return false;
#endif
        return app.minImageCount <= maxInternalImageCount &&
            app.imageArrayLayers == 1 && app.imageFormat == lower.imageFormat &&
            app.imageColorSpace == VK_COLOR_SPACE_SRGB_NONLINEAR_KHR && app.imageColorSpace == lower.imageColorSpace &&
            app.preTransform == VK_SURFACE_TRANSFORM_IDENTITY_BIT_KHR &&
            app.compositeAlpha == VK_COMPOSITE_ALPHA_OPAQUE_BIT_KHR &&
            app.imageExtent.width && app.imageExtent.height &&
            app.imageExtent.width == lower.imageExtent.width && app.imageExtent.height == lower.imageExtent.height &&
            app.imageSharingMode == VK_SHARING_MODE_EXCLUSIVE && lower.imageSharingMode == VK_SHARING_MODE_EXCLUSIVE &&
            (lower.imageUsage & VK_IMAGE_USAGE_TRANSFER_DST_BIT) && lower.presentMode == VK_PRESENT_MODE_IMMEDIATE_KHR;
    }
}

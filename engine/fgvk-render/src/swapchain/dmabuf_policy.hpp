/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once
#include "swapchain/internal_images.hpp"

namespace fgvk::layer {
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

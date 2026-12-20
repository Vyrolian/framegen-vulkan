/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once
#include <vulkan/vulkan_core.h>
namespace dma {
#ifdef FGVK_WAYLAND_DMABUF
bool exported(VkImage);
VkResult VKAPI_CALL commit(VkQueue, const VkPresentInfoKHR*);
#endif
inline PFN_vkQueuePresentKHR choose([[maybe_unused]] bool externalOutput, PFN_vkQueuePresentKHR lower) {
#ifdef FGVK_WAYLAND_DMABUF
    if (externalOutput)
        return commit;
#endif
    return lower;
}
inline VkImageMemoryBarrier external(VkImageMemoryBarrier b, [[maybe_unused]] uint32_t family) {
#ifdef FGVK_WAYLAND_DMABUF
    if (b.newLayout == VK_IMAGE_LAYOUT_PRESENT_SRC_KHR && exported(b.image)) {
        b.srcQueueFamilyIndex = family;
        b.dstQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT;
        b.newLayout = VK_IMAGE_LAYOUT_GENERAL;
        b.dstAccessMask = 0;
    } else if (b.oldLayout == VK_IMAGE_LAYOUT_UNDEFINED &&
               b.newLayout == VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL && exported(b.image)) {
        b.srcQueueFamilyIndex = VK_QUEUE_FAMILY_FOREIGN_EXT;
        b.dstQueueFamilyIndex = family;
        b.srcAccessMask = 0;
    }
#endif
    return b;
}
} // namespace dma

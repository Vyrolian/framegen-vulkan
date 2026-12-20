/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include <memory>
#include <optional>
#include <vector>
#include <vulkan/vulkan_core.h>
#include <vulkan/vulkan_wayland.h>

namespace vk {
class Vulkan;
}
namespace dma {
struct Window;
using Surface = std::shared_ptr<Window>;
enum class Binding { Unbound, Native, Dmabuf };
#ifdef FGVK_WAYLAND_DMABUF
bool enabled() noexcept;
Binding binding(VkSurfaceKHR);
unsigned commitLeadUs(const Surface&);
bool candidate(VkSurfaceKHR, VkInstance);
void remember(VkSurfaceKHR, VkInstance, const VkWaylandSurfaceCreateInfoKHR&, PFN_vkGetInstanceProcAddr);
void forget(VkSurfaceKHR);
Surface select(VkSurfaceKHR, bool eligible, const vk::Vulkan&, const VkSwapchainCreateInfoKHR&);
VkSurfaceKHR shadow(const Surface&);
bool fallback(VkSurfaceKHR);
void create(const Surface&, const vk::Vulkan&, VkSwapchainKHR, VkFormat, VkExtent2D, std::vector<VkImage>&,
            VkQueue);
void retire(VkSwapchainKHR);
bool active(VkSwapchainKHR);
std::optional<VkResult> acquire(VkSwapchainKHR, uint64_t, VkSemaphore, VkFence, uint32_t*);
#else
inline bool enabled() noexcept { return false; }
inline Binding binding(VkSurfaceKHR) { return Binding::Native; }
inline unsigned commitLeadUs(const Surface&) { return 0; }
inline void remember(VkSurfaceKHR, VkInstance, const VkWaylandSurfaceCreateInfoKHR&,
                     PFN_vkGetInstanceProcAddr) {}
inline void forget(VkSurfaceKHR) {}
inline Surface select(VkSurfaceKHR, bool, const vk::Vulkan&, const VkSwapchainCreateInfoKHR&) { return {}; }
inline VkSurfaceKHR shadow(const Surface&) { return VK_NULL_HANDLE; }
inline bool fallback(VkSurfaceKHR) { return false; }
inline void create(const Surface&, const vk::Vulkan&, VkSwapchainKHR, VkFormat, VkExtent2D,
                   std::vector<VkImage>&, VkQueue) {}
inline void retire(VkSwapchainKHR) {}
inline bool active(VkSwapchainKHR) { return false; }
inline std::optional<VkResult> acquire(VkSwapchainKHR, uint64_t, VkSemaphore, VkFence, uint32_t*) {
    return {};
}
#endif
} // namespace dma

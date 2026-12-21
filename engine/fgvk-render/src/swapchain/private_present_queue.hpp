/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once
#include <algorithm>
#include <optional>
#include <span>
#include <vector>
#include <vulkan/vulkan_core.h>

namespace fgvk::layer {
struct IncompatiblePresentQueue {
    uint32_t family;
    VkDeviceQueueCreateFlags flags;
};

inline bool outputComputeFamily(const VkQueueFamilyProperties& family) {
    return (family.queueFlags & VK_QUEUE_COMPUTE_BIT) && !(family.queueFlags & VK_QUEUE_GRAPHICS_BIT) &&
        family.timestampValidBits == 64;
}

// RADV lists the single graphics queue before its compute queues. Only
// inspect the returned prefix so truncated queries agree with full queries.
// Device creation uses the unmodified lower counts to append our worker.
template<typename Properties>
inline void reserveAmdOutputQueue(uint32_t vendor, uint32_t count, Properties* properties) {
    if (vendor != 0x1002 || !properties) return;
    bool singleGraphics = false;
    for (uint32_t i = 0; i < count; ++i) {
        auto& family = [&]() -> VkQueueFamilyProperties& {
            if constexpr (requires { properties[i].queueFamilyProperties; })
                return properties[i].queueFamilyProperties;
            else
                return properties[i];
        }();
        if (family.queueFlags & VK_QUEUE_GRAPHICS_BIT) {
            if (singleGraphics || family.queueCount != 1 || family.timestampValidBits != 64) return;
            singleGraphics = true;
        }
        if (!outputComputeFamily(family)) continue;
        if (singleGraphics && family.queueCount > 1) --family.queueCount;
        return;
    }
}

// Only reserve an ordinary compute queue. Presentation support is a
// property of each surface and must be checked later at swapchain creation.
inline std::optional<uint32_t> outputFamily(std::span<const VkQueueFamilyProperties> families,
        const VkDeviceCreateInfo& info) {
    for (uint32_t i = 0; i < families.size(); ++i) {
        const auto& f = families[i];
        if (!outputComputeFamily(f)) continue;
        uint64_t used{};
        bool flagged = false;
        for (const auto& q : std::span{info.pQueueCreateInfos, info.queueCreateInfoCount}) {
            if (q.queueFamilyIndex != i) continue;
            used += q.queueCount;
            flagged |= q.flags != 0;
        }
        if (!flagged && used < f.queueCount) return i;
    }
    return {};
}

// Include all application families, even non-presenting transfer queues.
// Keep the application arrays intact for native fallback and retry.
struct OutputSharing {
    std::vector<uint32_t> families;
    void add(uint32_t family) {
        if (std::ranges::find(families, family) == families.end()) families.push_back(family);
    }
    void apply(VkSwapchainCreateInfoKHR& info) const {
        if (families.size() < 2) return;
        info.imageSharingMode = VK_SHARING_MODE_CONCURRENT;
        info.queueFamilyIndexCount = static_cast<uint32_t>(families.size());
        info.pQueueFamilyIndices = families.data();
    }
};

enum class PresentFamilyRoute { Caller, Private, Native };

// An alternate caller may share the image with our work family. In that case
// the private queue can use the existing present waits without transferring ownership.
template<typename SurfaceSupport>
PresentFamilyRoute selectPresentFamilyRoute(std::span<const IncompatiblePresentQueue> queues,
        std::span<const uint32_t> sharingFamilies, uint32_t workFamily,
        bool hasPrivateQueue, SurfaceSupport&& surfaceSupport) {
    const auto sharesWith = [&](uint32_t family) {
        return std::ranges::find(sharingFamilies, family) != sharingFamilies.end();
    };
    bool alternate = false;
    for (const auto& queue : queues) {
        if (!sharingFamilies.empty() && !sharesWith(queue.family))
            continue;
        const auto supported = surfaceSupport(queue.family);
        if (!supported)
            return PresentFamilyRoute::Native;
        if (!*supported)
            continue;
        if (queue.flags != 0 || sharingFamilies.empty())
            return PresentFamilyRoute::Native;
        alternate = true;
    }
    if (!alternate)
        return PresentFamilyRoute::Caller;
    return hasPrivateQueue && sharesWith(workFamily) && surfaceSupport(workFamily).value_or(false)
        ? PresentFamilyRoute::Private : PresentFamilyRoute::Native;
}

// Own the changed arrays through lower vkCreateDevice. Preserve application
// indices, priorities, flags and per-family pNext chains byte-for-byte. Append
// one ordinary queue for the private present queue when the selected family has
// room; the application never sees it. With wantSpare, a second one follows it when
// the family still has room.
class PrivatePresentQueueRequest {
public:
    PrivatePresentQueueRequest(const VkDeviceCreateInfo& info,
            std::span<const VkQueueFamilyProperties> families,
            std::optional<uint32_t> family, const bool wantSpare = false) {
        if (!family || *family >= families.size()) return;
        uint64_t requestedTotal{};
        for (uint32_t i = 0; i < info.queueCreateInfoCount; ++i)
            if (info.pQueueCreateInfos[i].queueFamilyIndex == *family)
                requestedTotal += info.pQueueCreateInfos[i].queueCount;
        if (requestedTotal >= families[*family].queueCount) return;
        const uint32_t extra = wantSpare && families[*family].queueCount - requestedTotal >= 2 ? 2 : 1;
        for (uint32_t i = 0; i < info.queueCreateInfoCount; ++i) {
            const auto& requested = info.pQueueCreateInfos[i];
            if (requested.queueFamilyIndex != *family || requested.flags ||
                    requested.queueCount >= families[*family].queueCount ||
                    !requested.queueCount || !requested.pQueuePriorities) continue;
            queues.assign(info.pQueueCreateInfos, info.pQueueCreateInfos + info.queueCreateInfoCount);
            priorities.assign(requested.pQueuePriorities,
                requested.pQueuePriorities + requested.queueCount);
            // Each extra queue takes the priority of the last requested queue.
            for (uint32_t added = 0; added < extra; ++added)
                priorities.push_back(priorities.back());
            queues[i].pQueuePriorities = priorities.data();
            queues[i].queueCount += extra;
            index = requested.queueCount;
            if (extra == 2) spare = requested.queueCount + 1;
            break;
        }
    }
    void apply(VkDeviceCreateInfo& info) const {
        if (index) info.pQueueCreateInfos = queues.data();
    }
    std::optional<uint32_t> index;
    std::optional<uint32_t> spare;
private:
    std::vector<VkDeviceQueueCreateInfo> queues;
    std::vector<float> priorities;
};
}

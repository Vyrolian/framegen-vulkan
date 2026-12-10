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
// room; the application never sees it.
class PrivatePresentQueueRequest {
public:
    PrivatePresentQueueRequest(const VkDeviceCreateInfo& info,
            std::span<const VkQueueFamilyProperties> families,
            std::optional<uint32_t> family) {
        if (!family || *family >= families.size()) return;
        uint64_t requestedTotal{};
        for (uint32_t i = 0; i < info.queueCreateInfoCount; ++i)
            if (info.pQueueCreateInfos[i].queueFamilyIndex == *family)
                requestedTotal += info.pQueueCreateInfos[i].queueCount;
        if (requestedTotal >= families[*family].queueCount) return;
        constexpr uint32_t extra = 1;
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
            break;
        }
    }
    void apply(VkDeviceCreateInfo& info) const {
        if (index) info.pQueueCreateInfos = queues.data();
    }
    std::optional<uint32_t> index;
private:
    std::vector<VkDeviceQueueCreateInfo> queues;
    std::vector<float> priorities;
};
}

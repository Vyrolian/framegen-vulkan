/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include <memory>
#include <mutex>
#include <unordered_map>
#include <vector>

#include <vulkan/vulkan_core.h>

namespace fgvk::layer {

    // Publish only fully constructed entries. Visitors pin the record, then
    // take its own lock to use the context (which removal may have detached).
    // No driver call or worker join runs under the registry mutex.
    template<class Entry>
    class LiveSwapchains {
        using Handle = std::shared_ptr<Entry>;
        std::mutex mutex;
        std::unordered_map<VkSwapchainKHR, Handle> entries;
    public:
        void publish(VkSwapchainKHR key, const Handle& entry) {
            const std::lock_guard lock(mutex);
            entries.emplace(key, entry);
        }

        [[nodiscard]] Handle find(VkSwapchainKHR key) {
            const std::lock_guard lock(mutex);
            const auto found = entries.find(key);
            return found == entries.end() ? nullptr : found->second;
        }

        [[nodiscard]] Handle remove(VkSwapchainKHR key) {
            const std::lock_guard lock(mutex);
            auto node = entries.extract(key);
            return node.empty() ? nullptr : std::move(node.mapped());
        }

        template<class Visit>
        void visit(Visit&& visitEntry) {
            Handle single;
            std::vector<Handle> multiple;
            {
                const std::lock_guard lock(mutex);
                if (entries.empty()) return;
                if (entries.size() == 1) {
                    single = entries.begin()->second;
                } else {
                    multiple.reserve(entries.size());
                    for (const auto& pair : entries) multiple.push_back(pair.second);
                }
            }
            if (single) visitEntry(*single);
            for (const auto& entry : multiple) visitEntry(*entry);
        }
    };

}

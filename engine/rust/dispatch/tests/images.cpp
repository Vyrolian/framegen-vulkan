// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
#include "swapchain/internal_images.hpp"
#include <iostream>
using namespace fgvk::layer;

int main() {
    for (uint32_t mask = 0; mask < 4096; ++mask) {
        InternalImageGateInput gate{};
        gate.frameGenerationEnabled = !(mask & 1);
        gate.deferredPresentQueue = !(mask & 2);
        gate.applicationExtent = {1280, 720};
        gate.lowerExtent = {1280, (mask & 4) ? 721u : 720u};
        gate.applicationFormat = VK_FORMAT_R8G8B8A8_UNORM;
        gate.lowerFormat = (mask & 8) ? VK_FORMAT_B8G8R8A8_UNORM : gate.applicationFormat;
        gate.imageArrayLayers = (mask & 16) ? 2 : 1;
        gate.applicationMinImageCount = (mask & 32) ? 9 : 3;
        gate.lowerImageCount = (mask & 64) ? 1 : 5;
        gate.applicationFlags = (mask & 128) ? VK_SWAPCHAIN_CREATE_PROTECTED_BIT_KHR : internalImageAllowedCreateFlags();
        gate.applicationViewFormatCount = (mask & 256) ? 0 : 2;
        gate.formatBlitCapable = !(mask & 512);
        gate.imageFormatSupported = !(mask & 1024);
        const auto* reason = internalImagesIneligibleReason(gate);
        const auto count = internalImageCount(gate.applicationMinImageCount, gate.lowerImageCount, (mask & 2048) ? 2 : 0);
        std::cout << (reason ? reason : count ? "ok" : "surface-image-limit") << '\n';
    }
    for (uint32_t count = 2; count <= 8; ++count) {
        InternalImageRing ring(count);
        uint64_t signals[3]{};
        uint32_t seed = count;
        auto next = [&]() { return seed = 1664525u * seed + 1013904223u; };
        for (unsigned step = 0; step < 1024; ++step) {
            const auto op = (next() >> 16) % 6;
            const auto i = (next() >> 16) % (count + 1);
            const auto j = (next() >> 16) % (count + 1);
            const auto lane = (next() >> 16) % 3;
            int result = 0;
            ReleaseStamp stamp{};
            if (op < 2) {
                if (const auto acquired = ring.acquire()) {
                    result = int(*acquired) + 1;
                    stamp = ring.releaseValueOf(*acquired);
                }
            } else if (op == 2) {
                result = ring.present(i);
            } else if (op == 3) {
                result = ring.complete(i, signals[lane] + 1, static_cast<ReleaseTimeline>(lane));
                if (result) ++signals[lane];
            } else if (op == 4) {
                result = ring.release(i);
            } else {
                result = ring.releaseAll(std::array{i, j});
            }
            std::cout << op << ' ' << i << ' ' << j << ' ' << lane << ' ' << result << ' '
                      << int(stamp.timeline) << ' ' << stamp.value << '\n';
        }
    }
}

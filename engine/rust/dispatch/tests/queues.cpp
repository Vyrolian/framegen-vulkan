// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
#include "swapchain/private_present_queue.hpp"
#include <array>
#include <iostream>

using namespace fgvk::layer;

int main() {
    // Every pair of alternate families, every subset of sharing families,
    // both private queue states and three support states per family.
    for (unsigned flags = 0; flags < 4; ++flags) {
        const std::array<IncompatiblePresentQueue, 2> other{{{1, flags & 1}, {2, flags >> 1}}};
        for (unsigned mask = 0; mask < 8; ++mask) {
            std::vector<uint32_t> sharing;
            for (unsigned i = 0; i < 3; ++i)
                if (mask & (1u << i)) sharing.push_back(i);
            for (bool worker : {false, true}) {
                for (unsigned states = 0; states < 27; ++states) {
                    unsigned calls = 0;
                    const auto route = selectPresentFamilyRoute(other, sharing, 0, worker,
                        [&](unsigned family) -> std::optional<bool> {
                            calls = 4 * calls + family + 1;
                            const auto state = states / std::array{1u, 3u, 9u}[family] % 3;
                            if (state == 2) return {};
                            return state == 1;
                        });
                    std::cout << flags << ' ' << mask << ' ' << worker << ' ' << states << ' '
                              << static_cast<int>(route) << ' ' << calls << '\n';
                }
            }
        }
    }
}

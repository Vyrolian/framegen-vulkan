/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include <cstdlib>
#include <string_view>

namespace fgvk::layer {

// An explicit 0 records a control run. Unset keeps normal policy.
inline int pacingBenchmarkArm(const char* name, bool allowDriverPacing = false) noexcept {
    const char* text = std::getenv(name);
    if (text && allowDriverPacing && std::string_view(text) == "2") return 2;
    if (text && std::string_view(text) == "1") return 1;
    if (text && std::string_view(text) == "0") return 0;
    return -1;
}

inline int copyPhaseBenchmark() noexcept {
    static const int setting = pacingBenchmarkArm("FGVK_BENCH_COPY_PHASE");
    return setting;
}

inline int meteringBenchmark() noexcept {
    static const int setting = pacingBenchmarkArm("FGVK_BENCH_METERING", true);
    return setting;
}

}

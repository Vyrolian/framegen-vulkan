/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include <cstdint>
#include <cstdlib>
#include <string_view>

namespace fgvk::layer {

// An explicit 0 records the same benchmark with unchanged scheduling.
inline int copyPhaseBenchmark() noexcept {
    static const int setting = [] {
        const char* text = std::getenv("FGVK_BENCH_COPY_PHASE");
        if (text && std::string_view(text) == "1") return 1;
        if (text && std::string_view(text) == "0") return 0;
        return -1;
    }();
    return setting;
}

// Experimental 2x IMMEDIATE probe. All inputs are CLOCK_MONOTONIC nanoseconds.
// In the Cyberpunk trace, relative to the preceding real's GPU marker, a
// deadline 100-280 us into a 1.059 ms period often missed a copy opportunity.
// Only try when the previous real and the intervening G were likely fast.
// One nonblocking preparation 60 us before that boundary leaves the present
// at its original deadline. These constants are specific to the experiment.
[[nodiscard]] constexpr uint32_t copyPhaseAdvanceNs(int64_t previousSlot, int64_t marker,
        int64_t generatedStart, int64_t deadline) noexcept {
    if (previousSlot <= 0 || marker < previousSlot || marker - previousSlot > 900'000 ||
            generatedStart <= marker || deadline <= generatedStart ||
            deadline - marker > 25'000'000) return 0;
    constexpr int64_t period = 1'059'000;
    if ((generatedStart - marker) % period < 480'000) return 0;
    const int64_t phase = (deadline - marker) % period;
    if (phase < 100'000 || phase > 280'000) return 0;
    return static_cast<uint32_t>(phase + 60'000);
}

}

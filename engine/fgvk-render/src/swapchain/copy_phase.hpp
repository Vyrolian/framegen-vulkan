/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include <cstdint>

namespace fgvk::layer {

enum class CopyPhase : uint8_t { Off, Marker, Fixed };

// Keep the fixed probe independent of marker availability. A longer gap can
// cost another GPU scheduling turn between the copy and vkQueuePresentKHR.
inline constexpr uint32_t fixedCopyAdvanceNs = 300'000;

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

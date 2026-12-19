/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "helpers/frame_color_policy.hpp"

#include <cstdlib>
#include <iostream>

using namespace fgvk::backend;

int main() {
    for (const auto encoding : {FrameEncoding::Sdr8, FrameEncoding::SdrHighPrecision,
            FrameEncoding::ScRgbLinear, FrameEncoding::Hdr10Pq}) {
        if (useLocalFlow(encoding, 1, true) != (encoding == FrameEncoding::Sdr8) ||
                useLocalFlow(encoding, 1, false) || useLocalFlow(encoding, 0, true) ||
                useLocalFlow(encoding, 2, true) || useLocalFlow(encoding, 3, true)) {
            std::cerr << "Local flow must only run for an enabled SDR8 midpoint\n";
            return EXIT_FAILURE;
        }
        for (size_t outputs = 0; outputs <= 5; ++outputs) {
            const bool supported = encoding == FrameEncoding::Sdr8 && outputs >= 1 && outputs <= 4;
            if (useSleetFlow(encoding, outputs, 2560, 1440, true) != supported ||
                    useSleetFlow(encoding, outputs, 2560, 1440, false) ||
                    useSleetFlow(encoding, outputs, 1920, 1080, true) ||
                    useSleetFlow(encoding, outputs, 2560, 1600, true)) {
                std::cerr << "Unexpected Sleet selection for this device or surface\n";
                return EXIT_FAILURE;
            }
        }
        const bool pq = encoding == FrameEncoding::Hdr10Pq;
        if (requiresPqConversion(encoding) != pq ||
                usesHdrModel(encoding) != (encoding == FrameEncoding::ScRgbLinear || pq)) {
            std::cerr << "HDR colour policy changed an encoding's conversion or model constants\n";
            return EXIT_FAILURE;
        }
    }
    std::cout << "frame colour policy tests passed\n";
    return EXIT_SUCCESS;
}

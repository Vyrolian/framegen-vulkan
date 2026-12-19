/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "fgvk-backend/fgvk.hpp"

namespace fgvk::backend {
    /// PQ BT.2020 input and output are converted around the model's linear
    /// scRGB BT.709 space. Linear scRGB is already the model's space.
    [[nodiscard]] constexpr bool requiresPqConversion(
            FrameEncoding encoding) noexcept {
        return encoding == FrameEncoding::Hdr10Pq;
    }

    /// Sleet uses a fixed-size motion grid and subgroup-specific shaders.
    [[nodiscard]] constexpr bool useSleetFlow(FrameEncoding encoding, size_t outputs,
            uint32_t width, uint32_t height, bool deviceEnabled) noexcept {
        return deviceEnabled && encoding == FrameEncoding::Sdr8 && outputs >= 1 && outputs <= 4 &&
            width == 2560 && height == 1440;
    }

    /// The local motion model is trained for one SDR8 midpoint per source pair.
    [[nodiscard]] constexpr bool useLocalFlow(FrameEncoding encoding, size_t outputs,
            bool enabled) noexcept {
        return enabled && encoding == FrameEncoding::Sdr8 && outputs == 1;
    }

    /// Model constants select linear HDR/scRGB semantics for both HDR encodings.
    [[nodiscard]] constexpr bool usesHdrModel(FrameEncoding encoding) noexcept {
        return encoding == FrameEncoding::ScRgbLinear ||
            requiresPqConversion(encoding);
    }
}

/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once
#include <optional>

namespace fgvk::layer {
    enum class OutputRoute { Graphics, Compute, ComputeCopy, Dmabuf };

    constexpr OutputRoute gamescopeOutputRoute(std::optional<bool> computeSupport,
            bool compatible, bool privateGraphicsPresent, bool nvOverride) noexcept {
        if (!compatible || !computeSupport.has_value()) return OutputRoute::Graphics;
        if (*computeSupport || nvOverride) return OutputRoute::Compute;
        return privateGraphicsPresent ? OutputRoute::ComputeCopy : OutputRoute::Graphics;
    }

    constexpr OutputRoute chooseOutputRoute(bool computeAllowed, bool computeCompatible, bool dmaCompatible) {
        if (computeAllowed && computeCompatible) return OutputRoute::Compute;
        return dmaCompatible ? OutputRoute::Dmabuf : OutputRoute::Graphics;
    }

    // A surface can retain its existing transport or decline a new DMA-BUF binding.
    constexpr OutputRoute resolveOutputRoute(OutputRoute requested, bool hasTransport) noexcept {
        if (hasTransport) return OutputRoute::Dmabuf;
        return requested == OutputRoute::Dmabuf ? OutputRoute::Graphics : requested;
    }

    constexpr bool usesComputeCopies(OutputRoute route) noexcept {
        return route != OutputRoute::Graphics;
    }

    // ComputeCopy hands both copies back to graphics for presentation.
    constexpr bool usesComputePresent(OutputRoute route) noexcept {
        return route == OutputRoute::Compute || route == OutputRoute::Dmabuf;
    }

    constexpr bool workerSupportsRoute(OutputRoute route, bool computeOnly) noexcept {
        return !computeOnly || usesComputePresent(route);
    }

    constexpr const char* outputRouteName(OutputRoute route) noexcept {
        switch (route) {
            case OutputRoute::Graphics: return "graphics-wsi";
            case OutputRoute::Compute: return "compute-wsi";
            case OutputRoute::ComputeCopy: return "compute-copy-graphics-wsi";
            case OutputRoute::Dmabuf: return "dmabuf";
        }
        return "unknown";
    }
}

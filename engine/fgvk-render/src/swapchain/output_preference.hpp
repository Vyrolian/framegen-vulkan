/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once
#include <fgvk-common/configuration/config.hpp>
#include <atomic>
#include <cstdlib>
#include <string_view>

namespace fgvk::layer {
    // The profile supplies the default of each switch. A set environment variable decides its own switch.
    constexpr bool outputSwitch(const char* environment, bool configured) noexcept {
        return environment ? std::string_view(environment) != "0" : configured;
    }

    constexpr bool computePresentAllowed(ls::OutputPreference preference, const char* environment) noexcept {
        return outputSwitch(environment, preference == ls::OutputPreference::Auto);
    }

    constexpr bool dmabufAllowed(ls::OutputPreference preference, const char* environment) noexcept {
        return outputSwitch(environment, preference != ls::OutputPreference::Graphics);
    }

    // Written when the process selects its startup profile, before any device exists.
    inline std::atomic<ls::OutputPreference> configuredOutput{ls::OutputPreference::Auto};

    inline bool computePresentEnabled() noexcept {
        return computePresentAllowed(configuredOutput.load(std::memory_order_relaxed),
            std::getenv("FGVK_COMPUTE_PRESENT"));
    }

    inline bool dmabufEnabled() noexcept {
        return dmabufAllowed(configuredOutput.load(std::memory_order_relaxed), std::getenv("FGVK_DMABUF"));
    }
}

// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
#include "profile_update.hpp"
#include <iostream>

using namespace fgvk::layer;

int main() {
    ls::GameConf current;
    current.flow_scale = 1.0F;
    current.base_fps_cap = 60;
    for (unsigned base = 0; base < 4; ++base) {
        current.frame_generation_enabled = base & 1;
        current.performance_mode = base & 2;
        for (unsigned bits = 0; bits < 1024; ++bits) {
            auto next = current;
            if (bits & 1) next.gpu = "secondary";
            if (bits & 2) next.frame_generation_provisioned = false;
            if (bits & 4) next.swapchain_image_count_compatibility = true;
            constexpr float scales[] = {1.0F, 0.875F, 0.5F, 0.625F};
            next.flow_scale = scales[(bits >> 3) & 3];
            next.performance_mode = bits & 32;
            if (bits & 64) next.frame_generation_enabled = !current.frame_generation_enabled;
            if (bits & 128) next.base_fps_cap = 90;
            next.multiplier = 2 + (bits >> 8);
            const auto projection = projectProcessStaticProfileForLiveUpdate(current,next,true,false);
            const auto& runtime = projection.runtimeProfile;
            for (unsigned scenario = 0; scenario < 4; ++scenario) {
                const bool available = scenario != 0;
                const size_t spare = scenario == 3 ? 4 : 1;
                const bool fits = generatedFrameCapacityForActivePolicy(runtime) <= spare;
                const auto result = planProfileUpdate(current, runtime, 1, available, scenario >= 2 && fits);
                const auto& d = result.decision;
                const auto& p = result.appliedProfile;
                std::cout << base << ' ' << bits << ' ' << scenario << ' '
                    << projection.gpuSelectionPending << ' ' << projection.frameGenerationProvisioningPending << ' '
                    << projection.swapchainImageCountCompatibilityPending << ' '
                    << (p.gpu == current.gpu) << ' ' << p.frame_generation_provisioned << ' '
                    << p.swapchain_image_count_compatibility << ' '
                    << static_cast<unsigned>(p.flow_scale * 8) << ' ' << p.performance_mode << ' ' << p.frame_generation_enabled << ' '
                    << p.base_fps_cap << ' ' << p.multiplier << ' ' << effectiveBaseFpsCap(p) << ' '
                    << generatedFrameCapacityForActivePolicy(p) << ' ' << generatedFrameCapacityForProfile(p) << ' '
                    << static_cast<int>(d.action) << ' ' << d.frameGenerationChanged << ' '
                    << d.fixedMultiplierChanged << ' ' << d.baseFpsCapChanged << ' ' << d.frameGenerationBackendChanged << ' '
                    << d.generatedFrameCapacityExceeded << ' ' << d.frameGenerationPrivateRebuild << ' '
                    << d.swapchainRecreationDeferred << ' ' << d.processRestartDeferred << ' '
                    << guardedLiveProfileResourceRecreationAvailable(d,scenario >= 2,true) << '\n';
            }
        }
    }
}

/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "../helpers/managed_shader.hpp"
#include "../helpers/utils.hpp"

namespace fgvk::backend {

    struct OpticalFlowShaders {
        OpticalFlowShaders(const vk::Vulkan& vk, bool fp16);
        vk::Shader luma, search, filter, scale, midpoint, fit, guide, aggregate;
        vk::Shader synth, synthHighPrecision, pqToScRgb, scRgbToPq;
    };

    // Source-guide optical flow. Fit motion once per source pair and reuse the
    // field for each requested interpolation timestamp.
    class OpticalFlow {
    public:
        OpticalFlow(const Ctx& ctx, const OpticalFlowShaders& shaders,
            const std::pair<vk::Image, vk::Image>& sources,
            const std::vector<vk::Image>& outputs);

        void prepare(std::vector<VkImage>& images) const;
        void fit(const Ctx& ctx, const vk::CommandBuffer& cmd, size_t frame) const;
        void synthesize(const Ctx& ctx, const vk::CommandBuffer& cmd,
            size_t frame, size_t output) const;

    private:
        struct Pass {
            ManagedShader shader;
            VkExtent2D groups;
        };
        vk::Sampler nearest;
        vk::Buffer coarseSearch, quarterSearch, midpointSize, patchStride;
        std::vector<vk::Image> scratch;
        std::vector<ManagedShader> luma;
        VkExtent2D lumaGroups;
        std::array<std::vector<Pass>, 2> motion;
        std::array<std::vector<ManagedShader>, 2> synthesis;
        VkExtent2D synthesisGroups;
    };

}

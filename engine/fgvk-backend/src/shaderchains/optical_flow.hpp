/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "../helpers/managed_shader.hpp"
#include "../helpers/utils.hpp"

#include <functional>
#include <string_view>

namespace fgvk::backend {

    struct OpticalFlowShaders {
        OpticalFlowShaders(const vk::Vulkan& vk, bool fp16);
        vk::Shader luma, downLuma, search, filter, scale, midpoint, fit, guide, aggregate;
        vk::Shader synth, synthHighPrecision, synthPq, pqToScRgb, scRgbToPq;
    };

    /// Ends the named GP1 step after the commands recorded since the previous mark (see PassStepMarks).
    using OpticalFlowMark = std::function<void(std::string_view)>;

    // Source-guide optical flow. Fit motion once per source pair and reuse the
    // field for each requested interpolation timestamp.
    class OpticalFlow {
    public:
        OpticalFlow(const Ctx& ctx, const OpticalFlowShaders& shaders,
            const std::pair<vk::Image, vk::Image>& sources,
            const std::pair<vk::Image, vk::Image>& encodedSources,
            const std::vector<vk::Image>& outputs);

        void prepare(std::vector<VkImage>& images) const;
        /// Luma of the newest source slot, frame % 2, computed in the batch where that frame arrives.
        void luma(const Ctx& ctx, const vk::CommandBuffer& cmd, size_t frame,
            const OpticalFlowMark& mark) const;
        /// Motion fit from both slots' luma; `mark` ends each motion step.
        void fit(const Ctx& ctx, const vk::CommandBuffer& cmd, size_t frame,
            const OpticalFlowMark& mark) const;
        void synthesize(const Ctx& ctx, const vk::CommandBuffer& cmd,
            size_t frame, size_t output) const;

    private:
        struct Pass {
            ManagedShader shader;
            VkExtent2D groups;
            std::string_view step; // GP1 name of this motion pass
        };
        vk::Sampler nearest;
        std::vector<vk::Buffer> searchConstants;
        vk::Buffer midpointSize, patchStride;
        std::vector<vk::Image> scratch;
        std::array<std::vector<Pass>, 2> lumaPasses;
        std::array<std::vector<Pass>, 2> motion;
        std::array<std::vector<ManagedShader>, 2> synthesis;
        VkExtent2D synthesisGroups;
    };

}

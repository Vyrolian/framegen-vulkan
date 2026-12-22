/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "../helpers/lazy_shader.hpp"
#include "../helpers/managed_shader.hpp"
#include "../helpers/utils.hpp"

#include <functional>
#include <string_view>

namespace fgvk::backend {

    /// Shaders and weights of the Local 24k motion model, shared by every context of an instance.
    struct LocalFlowShaders {
        LocalFlowShaders(const vk::Vulkan& vk, bool fp16);
        LazyShader aggregate, evidence, hud;
        vk::Buffer motion, confidence;
    };

    /// Sleet's shaders and weights, shared by every context of an instance.
    struct SleetShaders {
        SleetShaders(const vk::Vulkan& vk, bool fp16, bool fastMode);
        bool fast;
        LazyShader luma, downLuma, search, wideSearch, filter, fine, scale, midpoint, fitSdr8,
            aggregateTrust, chooseLayer, estimate, relight, synthTimed;
        LazyShader hudDetect, hudInfer, hudFill, hudRestore;
        /// Keep these stages together. Mixing corrected midpoints with uncorrected timed outputs introduces a jump
        /// at higher multipliers.
        struct Stages {
            LazyShader stroke, vertices, synthPlainEvidence;
        };
        Stages pan;        // one generated output per pair (2x)
        Stages multiplied; // more than one
        [[nodiscard]] const Stages& stages(size_t capacity) const { return capacity == 1 ? this->pan : this->multiplied; }
        vk::Buffer motion, confidence;
    };

    struct OpticalFlowShaders {
        OpticalFlowShaders(const vk::Vulkan& vk, bool fp16);
        /// Build the shaders for the first context, then in the background the ones that a multiplier, resolution
        /// or colour change would need, and save the pipeline cache.
        void warm(bool localFlow, bool useSleet, size_t capacity) const;
        void stopWarming() const noexcept { this->warmup.stop(); }

        const vk::Vulkan* vk;
        bool useHalf;
        LazyShader luma, downLuma, search, wideSearch, filter, fine, scale, midpoint, fit, fitSdr8, guide, support,
            aggregate, aggregateTrust;
        LazyShader hudWork, hudNear, hudGate, hudDistanceRows, hudDistanceCols;
        LazyShader synthPlainEvidence, synthPlainEvidenceHighPrecision;
        LazyShader synthPlain, synthPlainHighPrecision, synthHud, synthHudHighPrecision;
        LazyShader pqToScRgb, scRgbToPq;
        LocalFlowShaders local;
        std::optional<SleetShaders> sleet; // only on devices that can run it
    private:
        mutable ShaderWarmup warmup; // last, so its threads end before the shaders do
    };

    /// Ends the named GP1 step after the commands recorded since the previous mark (see PassStepMarks).
    using OpticalFlowMark = std::function<void(std::string_view)>;

    // Source-guide optical flow. Fit motion once per source pair and reuse the
    // field for each requested interpolation timestamp.
    class OpticalFlow {
    public:
        OpticalFlow(const Ctx& ctx, const OpticalFlowShaders& shaders,
            const std::pair<vk::Image, vk::Image>& sources,
            const std::vector<vk::Image>& outputs, bool localFlow, bool sleetFlow);

        void prepare(std::vector<VkImage>& images) const;
        /// Luma of the newest source slot, frame % 2, computed in the batch where that frame arrives.
        void luma(const Ctx& ctx, const vk::CommandBuffer& cmd, size_t frame,
            const OpticalFlowMark& mark) const;
        /// Motion fit from both slots' luma; `mark` ends each motion step.
        void fit(const Ctx& ctx, const vk::CommandBuffer& cmd, size_t frame,
            const OpticalFlowMark& mark) const;
        void synthesize(const Ctx& ctx, const vk::CommandBuffer& cmd,
            size_t frame, size_t output, float timestamp, const OpticalFlowMark& mark) const;
        [[nodiscard]] bool usesSleet() const { return this->sleetFlow; }
        /// Initialize the state kept between source pairs. The images must be in GENERAL layout (see prepare()).
        void initialize(const vk::Vulkan& vk, VkCommandBuffer cmd) const;

        /// The two motion images that synthesis reads, written by the aggregate pass of each motion phase. Both are
        /// quarter resolution (the source size divided by 4, rounded up), rgba16f, and stay in GENERAL layout.
        /// Channels: dense = (shift x, shift y, trust cost, 0); competing = (best candidate x, y, second candidate x, y).
        /// Local flow stores visibility in dense.w and leaves competing unused.
        /// Sleet uses its own 896x464 grid and stores layer and HUD evidence in competing.
        /// Read-only, for the shader bench's --dump-flow. The layer never calls it.
        struct MotionImages {
            VkImage dense{VK_NULL_HANDLE};
            VkImage competing{VK_NULL_HANDLE};
            VkExtent2D extent{};
            VkFormat format{VK_FORMAT_UNDEFINED};
        };
        [[nodiscard]] MotionImages motionImages() const { return this->motionHandles; }

    private:
        struct Pass {
            ManagedShader shader;
            VkExtent2D groups;
            std::string_view step; // GP1 name of this pass or independent pair
            bool pairWithNext{false};
        };
        static constexpr VkExtent2D hudGroups{2560 / 32, 1440 / 32};
        bool sleetFlow{false};
        void setupSleet(const Ctx& ctx, const SleetShaders& shaders,
            const std::pair<vk::Image, vk::Image>& sources, const std::vector<vk::Image>& outputs);
        vk::Sampler nearest;
        std::vector<vk::Buffer> searchConstants;
        std::optional<vk::Buffer> midpointSize, patchStride;
        std::vector<vk::Image> scratch;
        std::array<std::vector<Pass>, 2> lumaPasses;
        std::array<std::vector<Pass>, 2> motion;
        struct Synthesis {
            ManagedShader plain;
            ManagedShader hud;
        };
        std::array<std::vector<Synthesis>, 2> synthesis;
        struct SleetOutput {
            ManagedShader vertices, relight, midpoint, timed, restore;
        };
        std::array<std::vector<SleetOutput>, 2> sleetOutputs;
        VkExtent2D synthesisGroups;
        // State kept between source pairs (images owned by `scratch`), cleared by initialize(): the previous motion
        // field for Sleet, the HUD counters otherwise.
        std::vector<VkImage> persistentImages;
        MotionImages motionHandles; // dense and competing handles, set by the constructor
    };

}

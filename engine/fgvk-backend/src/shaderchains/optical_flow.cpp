/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "optical_flow.hpp"
#include "../shaders/color_conversion_spirv.hpp"
#include "../shaders/optical_flow/spirv.hpp"

using namespace fgvk::backend;

OpticalFlowShaders::OpticalFlowShaders(const vk::Vulkan& vk, bool fp16)
    : luma(vk, optical_flow::half_luma, 1, 3, 0, 2),
      search(vk, fp16 ? std::span<const uint32_t>(optical_flow::half_search_fp16)
                      : std::span<const uint32_t>(optical_flow::half_search), 3, 1, 1, 2),
      filter(vk, optical_flow::coarse_filter, 1, 1, 0, 1),
      scale(vk, optical_flow::coarse_scale, 3, 1, 0, 1),
      midpoint(vk, optical_flow::half_midpoint, 3, 1, 1, 2),
      fit(vk, optical_flow::full_fit, 3, 1, 1, 2),
      guide(vk, optical_flow::source_patch, 3, 1, 1, 2),
      aggregate(vk, optical_flow::aggregate_motion, 3, 2, 1, 2),
      synth(vk, optical_flow::synth, 5, 1, 1, 2),
      synthHighPrecision(vk, optical_flow::synth_high_precision, 5, 1, 1, 2),
      pqToScRgb(vk, embedded::hdr10PqToScRgbSpirv, 1, 1, 0, 1),
      scRgbToPq(vk, embedded::scRgbToHdr10PqSpirv, 1, 1, 0, 1) {}

OpticalFlow::OpticalFlow(const Ctx& ctx, const OpticalFlowShaders& shaders,
        const std::pair<vk::Image, vk::Image>& sources, const std::vector<vk::Image>& outputs)
    : nearest(ctx.vk, VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE, VK_COMPARE_OP_NEVER,
          false, VK_FILTER_NEAREST),
      coarseSearch(ctx.vk, std::array<uint32_t, 4>{0, 0, 3, 4}),
      quarterSearch(ctx.vk, std::array<uint32_t, 4>{0, 0, 2, 4}),
      midpointSize(ctx.vk, std::array<uint32_t, 8>{
          (ctx.sourceExtent.width + 1) / 2, (ctx.sourceExtent.height + 1) / 2}),
      patchStride(ctx.vk, std::array<uint32_t, 8>{0, 0, 0, 0, 0, 3}),
      lumaGroups{(ctx.sourceExtent.width + 31) / 32, (ctx.sourceExtent.height + 15) / 16},
      synthesisGroups{(ctx.sourceExtent.width + 63) / 64, (ctx.sourceExtent.height + 7) / 8} {
    const auto half = add_shift_extent(ctx.sourceExtent, 1, 1);
    const auto quarter = add_shift_extent(ctx.sourceExtent, 3, 2);
    const auto eighth = add_shift_extent(ctx.sourceExtent, 7, 3);
    const auto coarseTiles = add_shift_extent(eighth, 7, 3);
    const auto quarterTiles = add_shift_extent(quarter, 7, 3);
    const auto halfTiles = add_shift_extent(half, 7, 3);
    const VkExtent2D patches{(quarter.width + 2) / 3, (quarter.height + 2) / 3};

    // References below are only used while creating descriptor sets.
    scratch.reserve(16);
    const auto image = [&](VkExtent2D extent, VkFormat format) -> const vk::Image& {
        return scratch.emplace_back(ctx.vk, extent, ctx.imageMemoryPool, format);
    };
    const auto& previousHalf = image(half, VK_FORMAT_R32_UINT);
    const auto& currentHalf = image(half, VK_FORMAT_R32_UINT);
    const auto& previousQuarter = image(quarter, VK_FORMAT_R32_UINT);
    const auto& currentQuarter = image(quarter, VK_FORMAT_R32_UINT);
    const auto& previousEighth = image(eighth, VK_FORMAT_R32_UINT);
    const auto& currentEighth = image(eighth, VK_FORMAT_R32_UINT);
    const auto& rawCoarse = image(coarseTiles, VK_FORMAT_R16G16B16A16_SINT);
    const auto& filteredCoarse = image(coarseTiles, VK_FORMAT_R16G16B16A16_SINT);
    const auto& seed = image(quarterTiles, VK_FORMAT_R16G16B16A16_SINT);
    const auto& rawQuarter = image(quarterTiles, VK_FORMAT_R16G16B16A16_SINT);
    const auto& filteredQuarter = image(quarterTiles, VK_FORMAT_R16G16B16A16_SINT);
    const auto& midpoint = image(halfTiles, VK_FORMAT_R16G16B16A16_SFLOAT);
    const auto& patchMotion = image(patches, VK_FORMAT_R16G16B16A16_SFLOAT);
    const auto& guide = image(quarterTiles, VK_FORMAT_R16G16B16A16_SFLOAT);
    const auto& dense = image(quarter, VK_FORMAT_R16G16B16A16_SFLOAT);
    const auto& competing = image(quarter, VK_FORMAT_R16G16B16A16_SFLOAT);

    const auto twoSamplers = [&]() {
        ManagedShaderBuilder builder;
        static_cast<void>(builder.sampler(nearest).sampler(ctx.eabSampler));
        return builder;
    };
    const auto filter = [&](const vk::Image& input, const vk::Image& output) {
        return ManagedShaderBuilder().sampled(input).storage(output).sampler(nearest)
            .build(ctx.vk, ctx.pool, shaders.filter);
    };
    lumaPasses.push_back(twoSamplers().sampled(sources.first).storage(previousHalf).storage(previousQuarter)
        .storage(previousEighth).build(ctx.vk, ctx.pool, shaders.luma));
    lumaPasses.push_back(twoSamplers().sampled(sources.second).storage(currentHalf).storage(currentQuarter)
        .storage(currentEighth).build(ctx.vk, ctx.pool, shaders.luma));

    for (size_t phase = 0; phase < motion.size(); ++phase) {
        const auto& aHalf = phase == 0 ? currentHalf : previousHalf;
        const auto& cHalf = phase == 0 ? previousHalf : currentHalf;
        const auto& a = phase == 0 ? currentQuarter : previousQuarter;
        const auto& c = phase == 0 ? previousQuarter : currentQuarter;
        const auto& aCoarse = phase == 0 ? currentEighth : previousEighth;
        const auto& cCoarse = phase == 0 ? previousEighth : currentEighth;
        const auto& first = phase == 0 ? sources.second : sources.first;
        const auto& last = phase == 0 ? sources.first : sources.second;
        auto& passes = motion.at(phase);
        passes.push_back({twoSamplers().sampled(cCoarse).sampled(aCoarse)
            .sampled(filteredCoarse).storage(rawCoarse).buffer(coarseSearch)
            .build(ctx.vk, ctx.pool, shaders.search), coarseTiles, "of-coarse-search"});
        passes.push_back({filter(rawCoarse, filteredCoarse),
            {(coarseTiles.width + 15) / 16, (coarseTiles.height + 3) / 4}, "of-coarse-filter"});
        passes.push_back({ManagedShaderBuilder().sampled(cCoarse).sampled(aCoarse)
            .sampled(filteredCoarse).storage(seed).sampler(nearest)
            .build(ctx.vk, ctx.pool, shaders.scale), add_shift_extent(quarterTiles, 3, 2), "of-coarse-scale"});
        passes.push_back({twoSamplers().sampled(c).sampled(a).sampled(seed)
            .storage(rawQuarter).buffer(quarterSearch).build(ctx.vk, ctx.pool, shaders.search),
            quarterTiles, "of-quarter-search"});
        passes.push_back({filter(rawQuarter, filteredQuarter),
            {(quarterTiles.width + 15) / 16, (quarterTiles.height + 3) / 4}, "of-quarter-filter"});
        passes.push_back({twoSamplers().sampled(cHalf).sampled(aHalf).sampled(filteredQuarter)
            .storage(midpoint).buffer(midpointSize).build(ctx.vk, ctx.pool, shaders.midpoint),
            {(halfTiles.width + 15) / 16, (halfTiles.height + 7) / 8}, "of-midpoint"});
        passes.push_back({twoSamplers().sampled(a).sampled(c).sampled(midpoint)
            .storage(patchMotion).buffer(patchStride).build(ctx.vk, ctx.pool, shaders.fit),
            {(patches.width + 15) / 16, (patches.height + 7) / 8}, "of-fit"});
        passes.push_back({twoSamplers().sampled(a).sampled(c).sampled(midpoint)
            .storage(guide).buffer(patchStride).build(ctx.vk, ctx.pool, shaders.guide),
            {(quarterTiles.width + 15) / 16, (quarterTiles.height + 7) / 8}, "of-guide"});
        passes.push_back({twoSamplers().sampled(a).sampled(c).sampled(patchMotion)
            .storage(dense).storage(competing).buffer(patchStride)
            .build(ctx.vk, ctx.pool, shaders.aggregate),
            {(quarter.width + 15) / 16, (quarter.height + 7) / 8}, "of-aggregate"});

        for (size_t i = 0; i < outputs.size(); ++i)
            synthesis.at(phase).push_back(twoSamplers().sampled(first).sampled(last)
                .sampled(dense).sampled(competing).sampled(guide).storage(outputs.at(i))
                .buffer(ctx.constantBuffers.at(i)).build(ctx.vk, ctx.pool,
                    ctx.highPrecision ? shaders.synthHighPrecision : shaders.synth));
    }
}

void OpticalFlow::prepare(std::vector<VkImage>& images) const {
    for (const auto& image : scratch)
        images.push_back(image.handle());
}

void OpticalFlow::luma(const Ctx& ctx, const vk::CommandBuffer& cmd, const size_t frame) const {
    // The newest source is slot frame % 2: the layer copies batch k into sourceImages[k % 2], and the
    // recording phases are a multiple of two, so the parity matches each recording. Every batch
    // computes its newest slot's luma once; the slot's luma images keep it until the slot is written again.
    lumaPasses.at(frame % 2).dispatch(ctx.vk, cmd, lumaGroups);
}

void OpticalFlow::fit(const Ctx& ctx, const vk::CommandBuffer& cmd, const size_t frame,
        const OpticalFlowMark& mark) const {
    for (const auto& pass : motion.at(frame % 2)) {
        pass.shader.dispatch(ctx.vk, cmd, pass.groups);
        mark(pass.step);
    }
}

void OpticalFlow::synthesize(const Ctx& ctx, const vk::CommandBuffer& cmd,
        size_t frame, size_t output) const {
    synthesis.at(frame % 2).at(output).dispatch(ctx.vk, cmd, synthesisGroups);
}

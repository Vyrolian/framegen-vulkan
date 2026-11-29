/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "optical_flow.hpp"
#include "../shaders/color_conversion_spirv.hpp"
#include "../shaders/optical_flow/spirv.hpp"

#include <algorithm>

using namespace fgvk::backend;

OpticalFlowShaders::OpticalFlowShaders(const vk::Vulkan& vk, bool fp16)
    : luma(vk, optical_flow::half_luma, 1, 3, 0, 2),
      downLuma(vk, optical_flow::down_luma, 1, 1, 0, 1),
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
      synthPq(vk, optical_flow::synth_pq, 7, 1, 1, 2),
      pqToScRgb(vk, embedded::hdr10PqToScRgbSpirv, 1, 1, 0, 1),
      scRgbToPq(vk, embedded::scRgbToHdr10PqSpirv, 1, 1, 0, 1) {}

OpticalFlow::OpticalFlow(const Ctx& ctx, const OpticalFlowShaders& shaders,
        const std::pair<vk::Image, vk::Image>& sources,
        const std::pair<vk::Image, vk::Image>& encodedSources, const std::vector<vk::Image>& outputs)
    : nearest(ctx.vk, VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE, VK_COMPARE_OP_NEVER,
          false, VK_FILTER_NEAREST),
      midpointSize(ctx.vk, std::array<uint32_t, 8>{
          (ctx.sourceExtent.width + 1) / 2, (ctx.sourceExtent.height + 1) / 2}),
      patchStride(ctx.vk, std::array<uint32_t, 8>{0, 0, 0, 0, 0, 3}),
      synthesisGroups{(ctx.sourceExtent.width + 63) / 64, (ctx.sourceExtent.height + 7) / 8} {
    constexpr uint32_t levelCount = 7;
    constexpr uint32_t quarterLevel = 2;
    std::array<VkExtent2D, levelCount> extents{}, tiles{};
    for (uint32_t level = 1; level < levelCount; ++level) {
        const auto extent = ctx.sourceExtent;
        extents[level] = level <= 3 ? add_shift_extent(extent, (1u << level) - 1, level)
            : VkExtent2D{std::max(1u, extent.width >> level), std::max(1u, extent.height >> level)};
        tiles[level] = add_shift_extent(extent, (8u << level) - 1, level + 3);
    }
    const auto quarter = extents[quarterLevel];
    const auto quarterTiles = tiles[quarterLevel];
    const auto halfTiles = tiles[1];
    const VkExtent2D patches{(quarter.width + 2) / 3, (quarter.height + 2) / 3};

    // Keep image references stable while creating descriptor sets.
    scratch.reserve(2 * (levelCount - 1) + 3 * (levelCount - quarterLevel) - 1 + 5);
    const auto image = [&](VkExtent2D extent, VkFormat format) -> const vk::Image* {
        return &scratch.emplace_back(ctx.vk, extent, ctx.imageMemoryPool, format);
    };
    std::array<std::array<const vk::Image*, levelCount>, 2> luma{};
    std::array<const vk::Image*, levelCount> raw{}, filtered{}, seed{};
    for (uint32_t level = 1; level < levelCount; ++level) {
        for (auto& slot : luma)
            slot[level] = image(extents[level], VK_FORMAT_R32_UINT);
        if (level < quarterLevel)
            continue;
        raw[level] = image(tiles[level], VK_FORMAT_R16G16B16A16_SINT);
        filtered[level] = image(tiles[level], VK_FORMAT_R16G16B16A16_SINT);
        if (level + 1 < levelCount)
            seed[level] = image(tiles[level], VK_FORMAT_R16G16B16A16_SINT);
        searchConstants.emplace_back(ctx.vk, std::array<uint32_t, 4>{0, 0, level, levelCount});
    }
    const auto& midpoint = *image(halfTiles, VK_FORMAT_R16G16B16A16_SFLOAT);
    const auto& patchMotion = *image(patches, VK_FORMAT_R16G16B16A16_SFLOAT);
    const auto& guide = *image(quarterTiles, VK_FORMAT_R16G16B16A16_SFLOAT);
    const auto& dense = *image(quarter, VK_FORMAT_R16G16B16A16_SFLOAT);
    const auto& competing = *image(quarter, VK_FORMAT_R16G16B16A16_SFLOAT);

    const auto twoSamplers = [&]() {
        ManagedShaderBuilder builder;
        static_cast<void>(builder.sampler(nearest).sampler(ctx.eabSampler));
        return builder;
    };
    const auto filter = [&](const vk::Image& input, const vk::Image& output) {
        return ManagedShaderBuilder().sampled(input).storage(output).sampler(nearest)
            .build(ctx.vk, ctx.pool, shaders.filter);
    };
    const VkExtent2D lumaGroups{(ctx.sourceExtent.width + 31) / 32, (ctx.sourceExtent.height + 15) / 16};
    // PQ conversion uses a separate working pair. Read the encoded pair for the still test.
    const bool pq = &sources != &encodedSources;
    for (size_t phase = 0; phase < motion.size(); ++phase) {
        const auto& newest = luma[phase];
        const auto& oldest = luma[1 - phase];
        const auto& source = phase == 0 ? sources.first : sources.second;
        auto& pyramid = lumaPasses[phase];
        pyramid.push_back({twoSamplers().sampled(source).storage(*newest[1]).storage(*newest[2])
            .storage(*newest[3]).build(ctx.vk, ctx.pool, shaders.luma), lumaGroups, "of-luma"});
        for (uint32_t level = 4; level < levelCount; ++level)
            pyramid.push_back({ManagedShaderBuilder().sampled(*newest[level - 1])
                .storage(*newest[level]).sampler(nearest).build(ctx.vk, ctx.pool, shaders.downLuma),
                {(extents[level].width + 15) / 16, (extents[level].height + 7) / 8}, "of-down-luma"});
        const auto& aHalf = *oldest[1];
        const auto& cHalf = *newest[1];
        const auto& a = *oldest[quarterLevel];
        const auto& c = *newest[quarterLevel];
        const auto& first = phase == 0 ? sources.second : sources.first;
        const auto& last = phase == 0 ? sources.first : sources.second;
        auto& passes = motion.at(phase);
        for (uint32_t level = levelCount - 1; level >= quarterLevel; --level) {
            const auto& prediction = seed[level] ? *seed[level] : *filtered[level];
            const bool quarterSearch = level == quarterLevel;
            const auto extent = tiles[level];
            passes.push_back({twoSamplers().sampled(*newest[level]).sampled(*oldest[level])
                .sampled(prediction).storage(*raw[level]).buffer(searchConstants.at(level - quarterLevel))
                .build(ctx.vk, ctx.pool, shaders.search), extent,
                quarterSearch ? "of-quarter-search" : "of-coarse-search"});
            passes.push_back({filter(*raw[level], *filtered[level]),
                {(extent.width + 15) / 16, (extent.height + 3) / 4},
                quarterSearch ? "of-quarter-filter" : "of-coarse-filter"});
            if (!quarterSearch)
                passes.push_back({ManagedShaderBuilder().sampled(*newest[level]).sampled(*oldest[level])
                    .sampled(*filtered[level]).storage(*seed[level - 1]).sampler(nearest)
                    .build(ctx.vk, ctx.pool, shaders.scale),
                    add_shift_extent(tiles[level - 1], 3, 2), "of-coarse-scale"});
        }
        passes.push_back({twoSamplers().sampled(cHalf).sampled(aHalf).sampled(*filtered[quarterLevel])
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

        for (size_t i = 0; i < outputs.size(); ++i) {
            auto builder = twoSamplers();
            static_cast<void>(builder.sampled(first).sampled(last)
                .sampled(dense).sampled(competing).sampled(guide));
            if (pq)
                static_cast<void>(builder.sampled(phase == 0 ? encodedSources.second : encodedSources.first)
                    .sampled(phase == 0 ? encodedSources.first : encodedSources.second));
            synthesis.at(phase).push_back(builder.storage(outputs.at(i))
                .buffer(ctx.constantBuffers.at(i)).build(ctx.vk, ctx.pool,
                    pq ? shaders.synthPq : ctx.highPrecision ? shaders.synthHighPrecision : shaders.synth));
        }
    }
}

void OpticalFlow::prepare(std::vector<VkImage>& images) const {
    for (const auto& image : scratch)
        images.push_back(image.handle());
}

void OpticalFlow::luma(const Ctx& ctx, const vk::CommandBuffer& cmd, const size_t frame,
        const OpticalFlowMark& mark) const {
    // The newest source is slot frame % 2: the layer copies batch k into sourceImages[k % 2], and the
    // recording phases are a multiple of two, so the parity matches each recording. Every batch
    // computes its newest slot's luma once; the slot's luma images keep it until the slot is written again.
    for (const auto& pass : lumaPasses.at(frame % 2)) {
        pass.shader.dispatch(ctx.vk, cmd, pass.groups);
        mark(pass.step);
    }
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

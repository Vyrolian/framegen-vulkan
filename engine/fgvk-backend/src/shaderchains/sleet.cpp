/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "optical_flow.hpp"
#include "../shaders/optical_flow/sleet/spirv.hpp"

#include <cassert>
#include <span>

using namespace fgvk::backend;

SleetShaders::SleetShaders(const vk::Vulkan& vk, bool fp16, bool fastMode)
    : fast(fastMode),
      luma(vk, sleet::half_luma, 1, 5, 0, 1),
      downLuma(vk, sleet::down_luma3, 1, 3, 0, 1),
      search(vk, fp16 ? std::span<const uint32_t>(sleet::half_search_fp16)
                      : std::span<const uint32_t>(sleet::half_search), 4, 1, 0, 1),
      wideSearch(vk, sleet::coarse_wide_search, 2, 1, 0, 1),
      filter(vk, sleet::coarse_filter, 1, 1, 0, 1),
      fine(vk, fast ? std::span<const uint32_t>(sleet::fine_search_fast)
                   : std::span<const uint32_t>(sleet::fine_search), 4, 1, 0, 1),
      scale(vk, sleet::coarse_scale, 3, 1, 0, 1),
      midpoint(vk, fast ? std::span<const uint32_t>(sleet::half_midpoint_fast)
                       : std::span<const uint32_t>(sleet::half_midpoint), 3, 1, 0, 1),
      fitSdr8(vk, fast ? std::span<const uint32_t>(sleet::full_fit_sdr8_fast)
                      : std::span<const uint32_t>(sleet::full_fit_sdr8), 5, 2, 0, 1),
      aggregateTrust(vk, fp16 ? std::span<const uint32_t>(sleet::aggregate_motion_trust_fp16)
                        : std::span<const uint32_t>(sleet::aggregate_motion_trust), 5, 1, 2, 2),
      chooseLayer(vk, sleet::choose_layer, 3, 1, 0, 1),
      estimate(vk, sleet::estimate, 5, 1, 0, 1),
      relight(vk, sleet::relight, 4, 1, 1, 2),
      synthTimed(vk, fast ? std::span<const uint32_t>(sleet::synth_timed_fast)
                         : std::span<const uint32_t>(sleet::synth_timed), 5, 1, 1, 2),
      hudDetect(vk, sleet::hud_detect, 2, 4, 0, 1),
      hudInfer(vk, fp16 ? std::span<const uint32_t>(sleet::hud_infer_fp16)
                        : std::span<const uint32_t>(sleet::hud_infer), 3, 3, 0, 1),
      hudFill(vk, sleet::hud_fill, 4, 2, 0, 1),
      hudRestore(vk, sleet::hud_restore, 5, 1, 1, 1),
      pan{
          .stroke{vk, fast ? std::span<const uint32_t>(sleet::stroke_fast_pan)
                           : std::span<const uint32_t>(sleet::stroke_pan), 3, 1, 0, 1},
          .vertices{vk, fast ? std::span<const uint32_t>(sleet::fit_vertices_fast_pan)
                             : std::span<const uint32_t>(sleet::fit_vertices), 2, 1, 1, 1},
          .synthPlainEvidence{vk, fast ? std::span<const uint32_t>(sleet::synth_plain_evidence_fast_pan)
                                       : std::span<const uint32_t>(sleet::synth_plain_evidence_pan), 5, 1, 0, 2},
      },
      multiplied{
          .stroke{vk, fast ? std::span<const uint32_t>(sleet::stroke_fast)
                           : std::span<const uint32_t>(sleet::stroke), 3, 1, 0, 1},
          .vertices{vk, fast ? std::span<const uint32_t>(sleet::fit_vertices_fast)
                             : std::span<const uint32_t>(sleet::fit_vertices), 2, 1, 1, 1},
          .synthPlainEvidence{vk, fast ? std::span<const uint32_t>(sleet::synth_plain_evidence_fast)
                                       : std::span<const uint32_t>(sleet::synth_plain_evidence), 5, 1, 0, 2},
      },
      motion(fp16 ? vk::Buffer(vk, sleet::motion_weights_fp16)
                  : vk::Buffer(vk, sleet::motion_weights_fp32)),
      confidence(fp16 ? vk::Buffer(vk, sleet::confidence_weights_fp16)
                      : vk::Buffer(vk, sleet::confidence_weights_fp32)) {}

void OpticalFlow::setupSleet(const Ctx& ctx, const SleetShaders& shaders,
        const std::pair<vk::Image, vk::Image>& sources, const std::vector<vk::Image>& outputs) {
    const auto& stages = shaders.stages(ctx.constantBuffers.size());
    constexpr uint32_t levelCount = 7;
    constexpr uint32_t quarterLevel = 2;
    std::array<VkExtent2D, levelCount> extents{}, tiles{};
    constexpr VkExtent2D flowExtent{3584, 1856};
    // Every level in this fixed pyramid has integral dimensions.
    constexpr auto coarseScale = 1u << (levelCount - 1);
    static_assert(flowExtent.width % coarseScale == 0 && flowExtent.height % coarseScale == 0);
    for (uint32_t level = 1; level < levelCount; ++level) {
        extents[level] = {flowExtent.width >> level, flowExtent.height >> level};
        tiles[level] = add_shift_extent(extents[level], 7, 3);
    }
    const auto quarter = extents[quarterLevel];
    const auto halfTiles = tiles[1];
    constexpr uint32_t stride = 4;
    const VkExtent2D patches{(quarter.width + stride - 1) / stride, (quarter.height + stride - 1) / stride};

    // Keep the referenced images stable while building the two phases.
    // Two luma pyramids, one raw and one refined image per search
    // level (four seeds and the filtered field), and fourteen fixed images.
    scratch.reserve(2 * (levelCount - 1) + 2 * (levelCount - quarterLevel) + 14);
    [[maybe_unused]] const size_t reserved = scratch.capacity();
    const auto image = [&](VkExtent2D extent, VkFormat format,
            VkImageUsageFlags usage = VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT) -> const vk::Image* {
        return &scratch.emplace_back(ctx.vk, extent, ctx.imageMemoryPool, format, usage);
    };
    std::array<std::array<const vk::Image*, levelCount>, 2> luma{};
    std::array<const vk::Image*, levelCount> raw{}, seed{};
    for (uint32_t level = 1; level < levelCount; ++level) {
        for (auto& slot : luma)
            slot[level] = image(extents[level], VK_FORMAT_R8_UINT);
        if (level < quarterLevel)
            continue;
        raw[level] = image(tiles[level], VK_FORMAT_R16G16B16A16_SINT);
        if (level + 1 < levelCount)
            seed[level] = image(tiles[level], VK_FORMAT_R16G16B16A16_SINT);
    }
    // The next pair's search reads this field before the filter replaces it.
    const auto& filtered = *image(tiles[quarterLevel], VK_FORMAT_R16G16B16A16_SINT,
        VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT);
    persistentImages = {filtered.handle()};
    const VkExtent2D samples{quarter.width/2+1,quarter.height/2+1};
    const std::array corners{image(samples, VK_FORMAT_R8G8B8A8_UNORM), image(samples, VK_FORMAT_R8G8B8A8_UNORM)};
    const std::array centers{image(quarter, VK_FORMAT_R8G8B8A8_UNORM), image(quarter, VK_FORMAT_R8G8B8A8_UNORM)};
    const auto& fineMotion = *image(halfTiles, VK_FORMAT_R16G16B16A16_SINT);
    const auto& midpoint = *image(halfTiles, VK_FORMAT_R16G16B16A16_SFLOAT);
    const auto& patchMotion = *image(patches, VK_FORMAT_R16G16B16A16_SFLOAT);
    const auto& dense = *image(quarter, VK_FORMAT_R16G16B16A16_SFLOAT, VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT);
    const auto& competing = *image(quarter, VK_FORMAT_R16G16B16A16_SFLOAT, VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT | VK_IMAGE_USAGE_TRANSFER_SRC_BIT);
    // Ordinary motion needs two 321x181 planes at each timestamp.
    // Exposure changes reuse this allocation for the 321x181 overlay
    // and 82x92 surface lattices. Keep all fits at full precision.
    const auto& light = *image({2 * 321, 181}, VK_FORMAT_R32G32B32A32_SFLOAT);
    const auto& flags = *image(hudGroups, VK_FORMAT_R32_UINT);
    const auto& matte = *image({1280, 720}, VK_FORMAT_R8G8B8A8_UNORM);
    const auto& cleanA = *image(ctx.sourceExtent, VK_FORMAT_R8G8B8A8_UNORM);
    const auto& cleanB = *image(ctx.sourceExtent, VK_FORMAT_R8G8B8A8_UNORM);
    // The images live in `scratch` for this object's whole life, so their handles stay valid for motionImages().
    motionHandles = MotionImages{dense.handle(), competing.handle(), quarter, VK_FORMAT_R16G16B16A16_SFLOAT};
    // A reallocation would leave the image pointers above dangling.
    assert(scratch.capacity() == reserved);

    const auto twoSamplers = [&]() {
        ManagedShaderBuilder builder;
        static_cast<void>(builder.sampler(nearest).sampler(ctx.eabSampler));
        return builder;
    };
    // Each 16x8 group writes one middle-luma texel per invocation.
    const VkExtent2D lumaGroups{(quarter.width + 15) / 16, (quarter.height + 7) / 8};
    for (size_t phase = 0; phase < motion.size(); ++phase) {
        const auto& newest = luma[phase];
        const auto& oldest = luma[1 - phase];
        const auto& source = phase == 0 ? sources.first : sources.second;
        auto& pyramid = lumaPasses[phase];
        pyramid.push_back({ManagedShaderBuilder().sampler(ctx.eabSampler).sampled(source)
            .storage(*newest[1]).storage(*newest[2]).storage(*newest[3])
            .storage(*corners[phase]).storage(*centers[phase]).build(ctx.vk, ctx.pool, shaders.luma),
            lumaGroups, "of-luma"});
        pyramid.push_back({ManagedShaderBuilder().sampled(*newest[3])
            .storage(*newest[4]).storage(*newest[5]).storage(*newest[6])
            .sampler(nearest).build(ctx.vk, ctx.pool, shaders.downLuma),
            add_shift_extent(extents[4], 15, 4), "of-down-luma"});
        const auto& aHalf = *oldest[1];
        const auto& cHalf = *newest[1];
        const auto& a = *oldest[quarterLevel];
        const auto& c = *newest[quarterLevel];
        const auto& first = phase == 0 ? sources.second : sources.first;
        const auto& last = phase == 0 ? sources.first : sources.second;
        auto& passes = motion.at(phase);
        for (uint32_t level = levelCount - 1; level >= quarterLevel; --level) {
            const auto extent = tiles[level];
            ManagedShaderBuilder search;
            static_cast<void>(search.sampler(nearest).sampled(*newest[level]).sampled(*oldest[level]));
            if (seed[level])
                static_cast<void>(search.sampled(*seed[level]).sampled(filtered));
            const vk::Shader& shader = seed[level] ? shaders.search : shaders.wideSearch;
            const bool quarterSearch = level == quarterLevel;
            passes.push_back({search.storage(*raw[level]).build(ctx.vk, ctx.pool, shader), extent,
                quarterSearch ? "of-quarter-search" : "of-coarse-search"});
            if (quarterSearch)
                passes.push_back({ManagedShaderBuilder().sampler(nearest).sampled(*raw[level])
                    .storage(filtered).build(ctx.vk, ctx.pool, shaders.filter),
                    {(extent.width + 15) / 16, (extent.height + 3) / 4}, "of-quarter-filter"});
            else
                passes.push_back({ManagedShaderBuilder().sampled(*newest[level]).sampled(*oldest[level])
                    .sampled(*raw[level]).storage(*seed[level - 1]).sampler(nearest)
                    .build(ctx.vk, ctx.pool, shaders.scale),
                    add_shift_extent(tiles[level - 1], 3, 2), "of-coarse-scale"});
        }
        // One workgroup per 32 px search block: split it into 16 px blocks where a followed character shares it
        // with the background.
        passes.push_back({ManagedShaderBuilder().sampler(nearest).sampled(c).sampled(filtered)
            .sampled(*centers[phase]).sampled(*centers[1-phase])
            .storage(fineMotion).build(ctx.vk, ctx.pool, shaders.fine),
            {(halfTiles.width + 1) / 2, (halfTiles.height + 1) / 2}, "of-fine-search"});
        passes.push_back({ManagedShaderBuilder().sampler(nearest).sampled(cHalf).sampled(aHalf).sampled(fineMotion)
            .storage(midpoint).build(ctx.vk, ctx.pool, shaders.midpoint),
            {(halfTiles.width + 15) / 16, (halfTiles.height + 7) / 8}, "of-midpoint"});
        passes.push_back({ManagedShaderBuilder().sampler(nearest).sampled(a).sampled(c).sampled(midpoint)
            .sampled(first).sampled(last).storage(patchMotion).storage(competing)
            .build(ctx.vk, ctx.pool, shaders.fitSdr8),
            {(patches.width + 15) / 16, (patches.height + 7) / 8}, "of-fit"});
        passes.push_back({twoSamplers().sampled(a).sampled(c).sampled(patchMotion)
            .sampled(aHalf).sampled(cHalf).storage(dense)
            .buffer(shaders.motion).buffer(shaders.confidence).build(ctx.vk, ctx.pool, shaders.aggregateTrust),
            {(quarter.width + 63) / 64, (quarter.height + 7) / 8}, "of-aggregate"});
        // The single scene workgroup and full-screen HUD detection
        // operate on disjoint images. Let the GPU run them together.
        passes.push_back({ManagedShaderBuilder().sampler(ctx.eabSampler)
            .sampled(*centers[1-phase]).sampled(*centers[phase]).sampled(dense)
            .storage(competing).readWriteStorage().build(ctx.vk, ctx.pool, shaders.chooseLayer),
            {1, 1}, "of-choose-layer+hud-detect", true});
        // Keep the original pair for motion and lighting. Only synthesis projects
        // the cleaned pair, shared by every timestamp in this phase.
        const auto hud = [&]() {
            ManagedShaderBuilder pass;
            static_cast<void>(pass.sampler(nearest).sampled(first).sampled(last));
            return pass;
        };
        passes.push_back({hud().storage(flags).storage(cleanA).storage(cleanB).storage(matte)
            .build(ctx.vk, ctx.pool, shaders.hudDetect),
            hudGroups, {}});
        // Only the full foreground search consumes the regional camera field.
        if (!shaders.fast) {
            passes.push_back({ManagedShaderBuilder().sampler(ctx.eabSampler)
                .sampled(*corners[1-phase]).sampled(*corners[phase]).sampled(dense)
                .sampled(*centers[1-phase]).sampled(*centers[phase])
                .storage(competing).readWriteStorage().build(ctx.vk, ctx.pool, shaders.estimate),
                {(quarter.width + 31) / 32, (quarter.height + 7) / 8}, "of-wide"});
        }
        passes.push_back({ManagedShaderBuilder().sampler(ctx.eabSampler).sampled(first).sampled(last).sampled(dense)
            .storage(competing).readWriteStorage().build(ctx.vk, ctx.pool, stages.stroke),
            {(ctx.sourceExtent.width + 63) / 64, (ctx.sourceExtent.height + 15) / 16}, "of-stroke+hud-infer", true});
        passes.push_back({hud().sampled(flags).storage(cleanA).storage(cleanB).storage(matte)
            .readWriteStorage().build(ctx.vk, ctx.pool, shaders.hudInfer), hudGroups, {}});
        passes.push_back({hud().sampled(flags).sampled(matte).storage(cleanA).storage(cleanB)
            .readWriteStorage().build(ctx.vk, ctx.pool, shaders.hudFill), hudGroups, "of-hud-fill"});
        // The output sets rotate while each phase shares one fitted field.
        static_assert(offsetof(ConstantBuffer, timestamp) == 28);
        for (size_t i = 0; i < outputs.size(); ++i) {
            const auto& time = ctx.constantBuffers.at(i % ctx.constantBuffers.size());
            const auto bind = [&]() {
                auto pass = twoSamplers();
                static_cast<void>(pass.sampled(cleanA).sampled(cleanB).sampled(dense).sampled(competing)
                    .sampled(light).storage(outputs.at(i)));
                return pass;
            };
            sleetOutputs.at(phase).push_back({
                ManagedShaderBuilder().sampler(ctx.eabSampler).sampled(dense).sampled(competing)
                    .storage(light).buffer(time).build(ctx.vk, ctx.pool, stages.vertices),
                twoSamplers().sampled(first).sampled(last).sampled(dense).sampled(competing)
                    .storage(light).buffer(time).build(ctx.vk, ctx.pool, shaders.relight),
                bind().build(ctx.vk, ctx.pool, stages.synthPlainEvidence),
                bind().buffer(time).build(ctx.vk, ctx.pool, shaders.synthTimed),
                hud().sampled(flags).sampled(cleanA).sampled(cleanB).storage(outputs.at(i))
                    .readWriteStorage().buffer(time).build(ctx.vk, ctx.pool, shaders.hudRestore),
            });
        }
    }
}

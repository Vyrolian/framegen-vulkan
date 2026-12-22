/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "optical_flow.hpp"
#include "../shaders/color_conversion_spirv.hpp"
#include "../shaders/optical_flow/spirv.hpp"

#include <algorithm>
#include <cassert>
#include <cstdlib>
#include <iostream>
#include <string_view>

using namespace fgvk::backend;

namespace {
// SDR8 fits one patch per midpoint cell. The high-precision forward guide
// uses the original, more densely overlapping patches.
constexpr uint32_t patch_stride(bool highPrecision) {
    return highPrecision ? 3u : 4u;
}

VkExtent2D flow_extent(VkExtent2D source) {
    static const uint32_t scale = [] {
        const char* v = std::getenv("FGVK_FLOW_SCALE");
        const uint32_t n = v ? static_cast<uint32_t>(std::strtoul(v, nullptr, 10)) : 2u;
        return n == 1u || n == 4u || n == 8u ? n : 2u;
    }();
    return {source.width * scale, source.height * scale};
}

// These SPIR-V modules are embedded as bytes.
std::span<const uint32_t> words(const std::vector<uint8_t>& code) {
    return {reinterpret_cast<const uint32_t*>(code.data()), code.size() / sizeof(uint32_t)};
}
}

OpticalFlowShaders::OpticalFlowShaders(const vk::Vulkan& vk, bool fp16)
    : vk(&vk), useHalf(fp16),
      luma(vk, optical_flow::half_luma, 1, 3, 0, 2),
      downLuma(vk, optical_flow::down_luma3, 1, 3, 0, 1),
      search(vk, fp16 ? std::span<const uint32_t>(optical_flow::half_search_fp16)
                      : std::span<const uint32_t>(optical_flow::half_search), 3, 1, 1, 2),
      wideSearch(vk, optical_flow::coarse_wide_search, 3, 1, 1, 2),
      filter(vk, optical_flow::coarse_filter, 1, 1, 0, 1),
      fine(vk, optical_flow::fine_search, 5, 1, 0, 2),
      scale(vk, optical_flow::coarse_scale, 3, 1, 0, 1),
      midpoint(vk, optical_flow::half_midpoint, 3, 1, 1, 2),
      fit(vk, optical_flow::full_fit, 3, 1, 1, 2),
      fitSdr8(vk, optical_flow::full_fit_sdr8, 3, 1, 1, 2),
      guide(vk, optical_flow::source_patch, 3, 1, 1, 2),
      support(vk, optical_flow::support, 2, 1, 1, 1),
      aggregate(vk, optical_flow::aggregate_motion, 3, 2, 1, 2),
      aggregateTrust(vk, optical_flow::aggregate_motion_trust, 6, 2, 1, 2),
      hudWork(vk, optical_flow::hud_work, 4, 2, 0, 1),
      hudNear(vk, optical_flow::hud_near, 4, 3, 0, 1),
      hudGate(vk, optical_flow::hud_gate, 1, 1, 0, 1),
      hudDistanceRows(vk, optical_flow::hud_distance_rows, 1, 1, 0, 1),
      hudDistanceCols(vk, optical_flow::hud_distance_cols, 1, 1, 0, 1),
      synthPlainEvidence(vk, optical_flow::synth_plain_evidence, 7, 8, 1, 2),
      synthPlainEvidenceHighPrecision(vk, optical_flow::synth_plain_evidence_high_precision, 7, 8, 1, 2),
      synthPlain(vk, optical_flow::synth_plain, 6, 2, 1, 2),
      synthPlainHighPrecision(vk, optical_flow::synth_plain_high_precision, 6, 2, 1, 2),
      synthHud(vk, optical_flow::synth_hud, 8, 1, 1, 2),
      synthHudHighPrecision(vk, optical_flow::synth_hud_high_precision, 8, 1, 1, 2),
      pqToScRgb(vk, words(embedded::hdr10PqToScRgbSpirv), 1, 1, 0, 1),
      scRgbToPq(vk, words(embedded::scRgbToHdr10PqSpirv), 1, 1, 0, 1),
      local(vk, fp16) {
    if (vk.sleetEnabled()) {
        // Fast is the default. Only FGVK_SLEET_FAST=0 selects the full path.
        const char* fast = std::getenv("FGVK_SLEET_FAST");
        sleet.emplace(vk, fp16, !(fast && std::string_view(fast) == "0"));
    }
}

void OpticalFlowShaders::warm(const bool localFlow, const bool useSleet, const size_t capacity) const {
    ShaderWarmup::List portable{&luma, &downLuma, &search, &wideSearch, &filter, &fine, &scale, &midpoint, &fit,
        &fitSdr8, &guide, &support, &aggregate, &aggregateTrust, &hudWork, &hudNear, &hudGate, &hudDistanceRows,
        &hudDistanceCols, &synthPlainEvidence, &synthPlainEvidenceHighPrecision, &synthPlain,
        &synthPlainHighPrecision, &synthHud, &synthHudHighPrecision, &pqToScRgb, &scRgbToPq};
    const auto save = [this] { this->vk->persistPipelineCache(); };
    const ShaderWarmup::List localModel{&local.aggregate, &local.evidence, &local.hud};
    if (!useSleet) {
        ShaderWarmup::List later;
        auto& list = localFlow ? portable : later;
        list.insert(list.end(), localModel.begin(), localModel.end());
        this->warmup.start(std::move(portable), std::move(later), save);
        return;
    }
    const auto& s = *this->sleet;
    const auto& now = s.stages(capacity);
    const auto& other = s.stages(capacity == 1 ? 2 : 1);
    // Slowest first, so that no long build is left for the end.
    ShaderWarmup::List urgent{&s.search, &now.synthPlainEvidence, &now.stroke, &s.chooseLayer, &s.hudInfer,
        &s.aggregateTrust, &s.relight, &s.synthTimed, &now.vertices, &s.fitSdr8, &s.wideSearch, &s.filter, &s.fine,
        &s.scale, &s.midpoint, &s.hudDetect, &s.hudFill, &s.hudRestore, &s.luma, &s.downLuma};
    if (!s.fast) urgent.push_back(&s.estimate);
    ShaderWarmup::List later{&other.synthPlainEvidence, &other.stroke, &other.vertices};
    later.insert(later.end(), portable.begin(), portable.end());
    later.insert(later.end(), localModel.begin(), localModel.end());
    this->warmup.start(std::move(urgent), std::move(later), save);
}

LocalFlowShaders::LocalFlowShaders(const vk::Vulkan& vk, bool fp16)
    : aggregate(vk, fp16 ? std::span<const uint32_t>(optical_flow::local_flow_fp16)
                         : std::span<const uint32_t>(optical_flow::local_flow), 5, 1, 2, 2),
      evidence(vk, optical_flow::local_evidence, 7, 8, 1, 2),
      hud(vk, optical_flow::local_hud, 8, 1, 1, 2),
      motion(fp16 ? vk::Buffer(vk, optical_flow::motion_weights_fp16)
                  : vk::Buffer(vk, optical_flow::motion_weights_fp32)),
      confidence(fp16 ? vk::Buffer(vk, optical_flow::confidence_weights_fp16)
                      : vk::Buffer(vk, optical_flow::confidence_weights_fp32)) {}

OpticalFlow::OpticalFlow(const Ctx& ctx, const OpticalFlowShaders& shaders,
        const std::pair<vk::Image, vk::Image>& sources, const std::vector<vk::Image>& outputs, bool localFlow, bool useSleet)
    : nearest(ctx.vk, VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE, VK_COMPARE_OP_NEVER,
          false, VK_FILTER_NEAREST),
      synthesisGroups{(ctx.sourceExtent.width + 63) / 64, (ctx.sourceExtent.height + 15) / 16} {
    shaders.warm(localFlow, useSleet, ctx.constantBuffers.size());
    if (useSleet) {
        sleetFlow = true;
        setupSleet(ctx, *shaders.sleet, sources, outputs);
        std::clog << "framegen-vulkan: optical flow: model=sleet precision="
                  << (shaders.useHalf ? "fp16" : "fp32") << " grid=896x464 hud=neural capacity="
                  << ctx.constantBuffers.size() << " fast=" << (shaders.sleet->fast ? 1 : 0) << '\n';
        return;
    }
    const auto* local = localFlow ? &shaders.local : nullptr;
    if (localFlow) {
        std::clog << "framegen-vulkan: optical flow: model=local24k precision="
                  << (shaders.useHalf ? "fp16" : "fp32") << '\n';
    }
    constexpr uint32_t levelCount = 7;
    constexpr uint32_t quarterLevel = 2;
    std::array<VkExtent2D, levelCount> extents{}, tiles{};
    // Motion runs on a virtual source FGVK_FLOW_SCALE times the real one (default 2): every level is one
    // finer, the dense field lands at half resolution and synthesis scales it back (MOTION_RATIO).
    const auto flowExtent = flow_extent(ctx.sourceExtent);
    for (uint32_t level = 1; level < levelCount; ++level) {
        const auto extent = flowExtent;
        extents[level] = level <= 3 ? add_shift_extent(extent, (1u << level) - 1, level)
            : VkExtent2D{std::max(1u, extent.width >> level), std::max(1u, extent.height >> level)};
        tiles[level] = add_shift_extent(extent, (8u << level) - 1, level + 3);
    }
    const auto quarter = extents[quarterLevel];
    const auto quarterTiles = tiles[quarterLevel];
    const auto halfTiles = tiles[1];
    const auto stride = patch_stride(ctx.highPrecision);
    midpointSize.emplace(ctx.vk, std::array<uint32_t, 8>{extents[1].width, extents[1].height});
    patchStride.emplace(ctx.vk, std::array<uint32_t, 8>{0, 0, 0, 0, 0, stride});
    const VkExtent2D patches{(quarter.width + stride - 1) / stride, (quarter.height + stride - 1) / stride};

    // Keep image references stable while creating descriptor sets, including the fifteen HUD images.
    scratch.reserve(2 * (levelCount - 1) + 3 * (levelCount - quarterLevel) - 1 + 6 + 15);
    [[maybe_unused]] const size_t reserved = scratch.capacity();
    const auto image = [&](VkExtent2D extent, VkFormat format,
            VkImageUsageFlags usage = VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT) -> const vk::Image* {
        return &scratch.emplace_back(ctx.vk, extent, ctx.imageMemoryPool, format, usage);
    };
    std::array<std::array<const vk::Image*, levelCount>, 2> luma{};
    std::array<const vk::Image*, levelCount> raw{}, filtered{}, seed{};
    for (uint32_t level = 1; level < levelCount; ++level) {
        for (auto& slot : luma)
            slot[level] = image(extents[level], VK_FORMAT_R8_UINT);
        if (level < quarterLevel)
            continue;
        raw[level] = image(tiles[level], VK_FORMAT_R16G16B16A16_SINT);
        filtered[level] = image(tiles[level], VK_FORMAT_R16G16B16A16_SINT);
        if (level + 1 < levelCount)
            seed[level] = image(tiles[level], VK_FORMAT_R16G16B16A16_SINT);
        searchConstants.emplace_back(ctx.vk, std::array<uint32_t, 4>{0, 0, level, levelCount});
    }
    const auto& fineMotion = *image(halfTiles, VK_FORMAT_R16G16B16A16_SINT);
    const auto& midpoint = *image(halfTiles, VK_FORMAT_R16G16B16A16_SFLOAT);
    const auto& patchMotion = *image(patches, VK_FORMAT_R16G16B16A16_SFLOAT);
    const auto& guide = ctx.highPrecision ? *image(quarterTiles, VK_FORMAT_R16G16B16A16_SFLOAT)
        : *image(patches, VK_FORMAT_R8_UNORM);
    const auto& dense = *image(quarter, VK_FORMAT_R16G16B16A16_SFLOAT);
    const auto& competing = *image(quarter, VK_FORMAT_R16G16B16A16_SFLOAT);
    // The images live in `scratch` for this object's whole life, so their handles stay valid for motionImages().
    motionHandles = MotionImages{dense.handle(), competing.handle(), quarter, VK_FORMAT_R16G16B16A16_SFLOAT};
    const VkExtent2D hudBlockExtent{(ctx.sourceExtent.width + 15) / 16, (ctx.sourceExtent.height + 15) / 16};
    constexpr auto clearedUsage = VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT
        | VK_IMAGE_USAGE_TRANSFER_DST_BIT;
    const auto& hudCounters = *image(ctx.sourceExtent, VK_FORMAT_R8_UINT, clearedUsage);
    const std::array hudCoreTiles{
        image(hudBlockExtent, VK_FORMAT_R8_UINT, clearedUsage),
        image(hudBlockExtent, VK_FORMAT_R8_UINT, clearedUsage),
    };
    const auto& hudMoving = *image(hudBlockExtent, VK_FORMAT_R8_UNORM, clearedUsage);
    const auto& hudGate = *image(hudBlockExtent, VK_FORMAT_R8_UNORM, clearedUsage);
    // One flag per 16x16 block: any overlay texel in the block. Its Chebyshev distance field, in two separable passes.
    const VkExtent2D hudCoreExtent{(ctx.sourceExtent.width + 7) / 8, (ctx.sourceExtent.height + 7) / 8};
    const auto& hudCore = *image(hudCoreExtent, VK_FORMAT_R32G32_UINT, clearedUsage);
    // 1 = the tile's hudNear texels may hold values below 16 (cleared on the tile's next idle near pass).
    const auto& hudNearDirty = *image(hudBlockExtent, VK_FORMAT_R8_UINT, clearedUsage);
    const auto& hudNear = *image(ctx.sourceExtent, VK_FORMAT_R8_UINT, clearedUsage);
    const auto& hudGroups = *image(synthesisGroups, VK_FORMAT_R8_UINT);
    const auto& hudTiles = *image(hudBlockExtent, VK_FORMAT_R8_UNORM);
    const auto& hudWork = *image(hudBlockExtent, VK_FORMAT_R8_UINT);
    const auto& hudCoreVersion = *image(hudBlockExtent, VK_FORMAT_R32_UINT, clearedUsage);
    const auto& hudNearStamp = *image(hudBlockExtent, VK_FORMAT_R32_UINT, clearedUsage);
    const auto& hudRowDistance = *image(hudBlockExtent, VK_FORMAT_R8_UINT);
    const auto& hudDistance = *image(hudBlockExtent, VK_FORMAT_R8_UINT);
    // A reallocation would leave the image pointers above dangling.
    assert(scratch.capacity() == reserved);
    persistentImages = {hudCounters.handle(), hudCoreTiles[0]->handle(), hudCoreTiles[1]->handle(),
        hudMoving.handle(), hudGate.handle(), hudNearDirty.handle(), hudCore.handle(),
        hudCoreVersion.handle(), hudNearStamp.handle(), hudNear.handle()};

    const auto twoSamplers = [&]() {
        ManagedShaderBuilder builder;
        static_cast<void>(builder.sampler(nearest).sampler(ctx.eabSampler));
        return builder;
    };
    const auto filter = [&](const vk::Image& input, const vk::Image& output) {
        return ManagedShaderBuilder().sampled(input).storage(output).sampler(nearest)
            .build(ctx.vk, ctx.pool, shaders.filter);
    };
    const VkExtent2D lumaGroups{(flowExtent.width + 31) / 32, (flowExtent.height + 15) / 16};
    for (size_t phase = 0; phase < motion.size(); ++phase) {
        const auto& newest = luma[phase];
        const auto& oldest = luma[1 - phase];
        const auto& source = phase == 0 ? sources.first : sources.second;
        auto& pyramid = lumaPasses[phase];
        pyramid.push_back({twoSamplers().sampled(source).storage(*newest[1]).storage(*newest[2])
            .storage(*newest[3]).build(ctx.vk, ctx.pool, shaders.luma), lumaGroups, "of-luma"});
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
            const auto& prediction = seed[level] ? *seed[level] : *filtered[level];
            const bool quarterSearch = level == quarterLevel;
            const auto extent = tiles[level];
            passes.push_back({twoSamplers().sampled(*newest[level]).sampled(*oldest[level])
                .sampled(prediction).storage(*raw[level]).buffer(searchConstants.at(level - quarterLevel))
                .build(ctx.vk, ctx.pool, level + 1 == levelCount ? shaders.wideSearch : shaders.search), extent,
                quarterSearch ? "of-quarter-search" : "of-coarse-search"});
            if (quarterSearch)
                passes.push_back({filter(*raw[level], *filtered[level]),
                    {(extent.width + 15) / 16, (extent.height + 3) / 4}, "of-quarter-filter"});
            else
                passes.push_back({ManagedShaderBuilder().sampled(*newest[level]).sampled(*oldest[level])
                    .sampled(*raw[level]).storage(*seed[level - 1]).sampler(nearest)
                    .build(ctx.vk, ctx.pool, shaders.scale),
                    add_shift_extent(tiles[level - 1], 3, 2), "of-coarse-scale"});
        }
        // One workgroup per 32 px search block: split it into 16 px blocks where a followed character shares it
        // with the background.
        passes.push_back({twoSamplers().sampled(c).sampled(a).sampled(*filtered[quarterLevel]).sampled(last)
            .sampled(first).storage(fineMotion).build(ctx.vk, ctx.pool, shaders.fine),
            {(halfTiles.width + 1) / 2, (halfTiles.height + 1) / 2}, "of-fine-search"});
        passes.push_back({twoSamplers().sampled(cHalf).sampled(aHalf).sampled(fineMotion)
            .storage(midpoint).buffer(*midpointSize).build(ctx.vk, ctx.pool, shaders.midpoint),
            {(halfTiles.width + 15) / 16, (halfTiles.height + 7) / 8}, "of-midpoint"});
        passes.push_back({twoSamplers().sampled(a).sampled(c).sampled(midpoint)
            .storage(patchMotion).buffer(*patchStride)
            .build(ctx.vk, ctx.pool, ctx.highPrecision ? shaders.fit : shaders.fitSdr8),
            {(patches.width + 15) / 16, (patches.height + 7) / 8}, "of-fit"});
        // Only high-precision synthesis calls selectWarp and reads the forward guide.
        if (ctx.highPrecision)
            passes.push_back({twoSamplers().sampled(a).sampled(c).sampled(midpoint)
                .storage(guide).buffer(*patchStride).build(ctx.vk, ctx.pool, shaders.guide),
                {(quarterTiles.width + 15) / 16, (quarterTiles.height + 7) / 8}, "of-guide"});
        else if (!local)
            passes.push_back({ManagedShaderBuilder().sampled(patchMotion).sampled(a).sampler(nearest)
                .storage(guide).buffer(*patchStride).build(ctx.vk, ctx.pool, shaders.support),
                {(patches.width + 15) / 16, (patches.height + 7) / 8}, "of-support"});
        // SDR also scores each texel's vector against the source images for the synthesis fade, which high
        // precision does not have.
        auto aggregate = twoSamplers();
        static_cast<void>(aggregate.sampled(a).sampled(c).sampled(patchMotion));
        if (local) {
            // Each lane predicts four texels. Both phases reuse the same immutable weights.
            passes.push_back({aggregate.sampled(aHalf).sampled(cHalf).storage(dense)
                .buffer(local->motion).buffer(local->confidence).build(ctx.vk, ctx.pool, local->aggregate),
                {(quarter.width + 31) / 32, (quarter.height + 15) / 16}, "of-aggregate"});
        } else {
            if (!ctx.highPrecision)
                static_cast<void>(aggregate.sampled(aHalf).sampled(cHalf).sampled(guide));
            passes.push_back({aggregate.storage(dense).storage(competing).buffer(*patchStride)
                .build(ctx.vk, ctx.pool, ctx.highPrecision ? shaders.aggregate : shaders.aggregateTrust),
                {(quarter.width + 15) / 16, (quarter.height + 7) / 8}, "of-aggregate"});
        }
        const VkExtent2D hudTileGroups{(hudBlockExtent.width + 15) / 16, (hudBlockExtent.height + 15) / 16};
        // One lane per tile marks the tiles hud_near must run (about 10%); the rest leave on one fetch.
        passes.push_back({ManagedShaderBuilder().sampled(*hudCoreTiles[0]).sampled(*hudCoreTiles[1])
            .sampled(hudNearDirty).sampled(hudCoreVersion).sampler(nearest).storage(hudWork).storage(hudNearStamp)
            .build(ctx.vk, ctx.pool, shaders.hudWork),
            hudTileGroups, "of-hud-work"});
        passes.push_back({ManagedShaderBuilder().sampled(hudCore).sampled(*hudCoreTiles[0])
            .sampled(*hudCoreTiles[1]).sampled(hudWork).sampler(nearest).storage(hudNear).storage(hudTiles)
            .storage(hudNearDirty).build(ctx.vk, ctx.pool, shaders.hudNear), hudBlockExtent, "of-hud-near"});
        passes.push_back({ManagedShaderBuilder().sampled(hudMoving).sampler(nearest)
            .storage(hudGate).build(ctx.vk, ctx.pool, shaders.hudGate),
            hudTileGroups, "of-hud-gate"});
        passes.push_back({ManagedShaderBuilder().sampled(hudTiles).sampler(nearest)
            .storage(hudRowDistance).build(ctx.vk, ctx.pool, shaders.hudDistanceRows),
            hudTileGroups, "of-hud-distance-rows"});
        passes.push_back({ManagedShaderBuilder().sampled(hudRowDistance).sampler(nearest)
            .storage(hudDistance).build(ctx.vk, ctx.pool, shaders.hudDistanceCols),
            hudTileGroups, "of-hud-distance-cols"});

        for (size_t outputIndex = 0; outputIndex < outputs.size(); ++outputIndex) {
            const size_t i = outputIndex % ctx.constantBuffers.size();
            auto plain = twoSamplers();
            static_cast<void>(plain.sampled(first).sampled(last).sampled(dense).sampled(competing)
                .sampled(guide).sampled(hudDistance).storage(outputs.at(outputIndex)).storage(hudGroups)
                .buffer(ctx.constantBuffers.at(i)));
            const LazyShader* plainShader = ctx.highPrecision ? &shaders.synthPlainHighPrecision : &shaders.synthPlain;
            if (i == 0) {
                static_cast<void>(plain.sampled(hudGate).storage(hudCounters).storage(hudCore)
                    .storage(*hudCoreTiles[0]).storage(hudMoving).storage(*hudCoreTiles[1]).storage(hudCoreVersion));
                plainShader = local ? &local->evidence :
                    ctx.highPrecision ? &shaders.synthPlainEvidenceHighPrecision : &shaders.synthPlainEvidence;
            }

            auto hud = twoSamplers();
            synthesis.at(phase).push_back({
                plain.build(ctx.vk, ctx.pool, *plainShader),
                hud.sampled(first).sampled(last).sampled(dense).sampled(competing).sampled(guide)
                    .sampled(hudDistance).sampled(hudNear).sampled(hudGroups).storage(outputs.at(outputIndex))
                    .buffer(ctx.constantBuffers.at(i)).build(ctx.vk, ctx.pool,
                        local ? local->hud : ctx.highPrecision ? shaders.synthHudHighPrecision : shaders.synthHud),
            });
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
    const auto& passes = motion.at(frame % 2);
    for (size_t i = 0; i < passes.size(); ++i) {
        const auto& pass = passes[i];
        if (pass.pairWithNext) {
            const auto& next = passes.at(++i);
            const std::array pair{
                ManagedDispatch{std::cref(pass.shader), pass.groups},
                ManagedDispatch{std::cref(next.shader), next.groups},
            };
            ManagedShader::dispatchIndependent(ctx.vk, cmd, pair);
        } else {
            pass.shader.dispatch(ctx.vk, cmd, pass.groups);
        }
        mark(pass.step);
    }
}

void OpticalFlow::synthesize(const Ctx& ctx, const vk::CommandBuffer& cmd,
        size_t frame, size_t output, float timestamp, const OpticalFlowMark& mark) const {
    if (usesSleet()) {
        const auto& pass = sleetOutputs.at(frame % 2).at(output);
        // These passes select mutually exclusive scene modes. Each active
        // mode populates the same full-precision scratch before synthesis.
        pass.vertices.dispatch(ctx.vk, cmd, {(321 * 181 + 127) / 128, 1});
        mark("of-vertices");
        // 21 x 23 tiles of overlay vertices, then four scene vertices per group.
        pass.relight.dispatch(ctx.vk, cmd, {21 * 23 + 82 * 92 / 4, 1});
        mark("of-relight");
        const auto& shader = timestamp == 0.5F ? pass.midpoint : pass.timed;
        shader.dispatch(ctx.vk, cmd, synthesisGroups);
        mark("optical-flow-synthesis");
        pass.restore.dispatch(ctx.vk, cmd, hudGroups);
        mark("of-hud-restore");
        return;
    }
    const auto& passes = synthesis.at(frame % 2).at(output);
    passes.plain.dispatch(ctx.vk, cmd, synthesisGroups);
    mark("optical-flow-synthesis");
    // ManagedShader inserts the compute dependency before reading the plain pass's group flags.
    passes.hud.dispatch(ctx.vk, cmd, synthesisGroups);
    mark("optical-flow-synthesis-hud");
}

void OpticalFlow::initialize(const vk::Vulkan& vk, const VkCommandBuffer cmd) const {
    // Start with no motion history, or with zero HUD counters and a closed gate, for the first pair.
    const VkImageSubresourceRange range{VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1};
    const VkClearColorValue zero{};
    const VkClearColorValue far{.uint32 = {16}};
    std::vector<VkImageMemoryBarrier> barriers(persistentImages.size());
    for (size_t i = 0; i < barriers.size(); ++i) {
        const auto& value = !usesSleet() && i + 1 == barriers.size() ? far : zero;
        vk.df().CmdClearColorImage(cmd, persistentImages[i], VK_IMAGE_LAYOUT_GENERAL, &value, 1, &range);
        barriers[i] = VkImageMemoryBarrier{
            .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
            .srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT,
            .dstAccessMask = VK_ACCESS_SHADER_READ_BIT | VK_ACCESS_SHADER_WRITE_BIT,
            .oldLayout = VK_IMAGE_LAYOUT_GENERAL,
            .newLayout = VK_IMAGE_LAYOUT_GENERAL,
            .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
            .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
            .image = persistentImages[i],
            .subresourceRange = range,
        };
    }
    vk.df().CmdPipelineBarrier(cmd,
        VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
        0, 0, nullptr, 0, nullptr, static_cast<uint32_t>(barriers.size()), barriers.data());
}

/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "fgvk-common/vulkan/sampler.hpp"
#include "fgvk-common/helpers/errors.hpp"
#include "fgvk-common/helpers/pointers.hpp"
#include "fgvk-common/vulkan/vulkan.hpp"

#include <vulkan/vulkan_core.h>

using namespace vk;

namespace {
    /// create a sampler
    ls::owned_ptr<VkSampler> createSampler(const vk::Vulkan& vk,
            VkSamplerAddressMode mode, VkCompareOp compare, bool white, VkFilter filter) {
        VkSampler handle{};

        const VkSamplerCreateInfo samplerInfo{
            .sType = VK_STRUCTURE_TYPE_SAMPLER_CREATE_INFO,
            .magFilter = filter,
            .minFilter = filter,
            .mipmapMode = filter == VK_FILTER_NEAREST
                ? VK_SAMPLER_MIPMAP_MODE_NEAREST : VK_SAMPLER_MIPMAP_MODE_LINEAR,
            .addressModeU = mode,
            .addressModeV = mode,
            .addressModeW = mode,
            .compareOp = compare,
            .maxLod = VK_LOD_CLAMP_NONE,
            .borderColor =
                white ? VK_BORDER_COLOR_FLOAT_OPAQUE_WHITE
                    : VK_BORDER_COLOR_FLOAT_TRANSPARENT_BLACK
        };
        auto res = vk.df().CreateSampler(vk.dev(), &samplerInfo, VK_NULL_HANDLE, &handle);
        if (res != VK_SUCCESS)
            throw ls::vulkan_error(res, "vkCreateSampler() failed");

        return ls::owned_ptr<VkSampler>(
            new VkSampler(handle),
            [dev = vk.dev(), defunc = vk.df().DestroySampler](VkSampler& sampler) {
                defunc(dev, sampler, VK_NULL_HANDLE);
            }
        );
    }
}

Sampler::Sampler(const vk::Vulkan& vk, VkSamplerAddressMode mode, VkCompareOp compare, bool white, VkFilter filter)
    : sampler(createSampler(vk, mode, compare, white, filter)) {}

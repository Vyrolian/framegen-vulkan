/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "context_impl.hpp"
#include "helpers/black_image.hpp"
#include "helpers/limits.hpp"
#include "helpers/frame_color_policy.hpp"
#include <cstdlib>
#include <string_view>
#include <exception>

using namespace fgvk;
using namespace fgvk::backend;

namespace {
    /// import source images
    std::pair<vk::Image, vk::Image> importSourceImages(const vk::Vulkan& vk,
            ls::FileDescriptorScope& sourceFds,
            VkExtent2D extent, VkFormat format) {
        try {
            return {
                vk::Image(vk, extent, format,
                    sourceExchangeImageUsage, sourceFds.take()),
                vk::Image(vk, extent, format,
                    sourceExchangeImageUsage, sourceFds.take())
            };
        } catch (const std::exception& e) {
            throw backend::error("Unable to import destination images", e);
        }
    }
    /// import destination images
    std::vector<vk::Image> importDestinationImages(const vk::Vulkan& vk,
            ls::FileDescriptorScope& destFds,
            VkExtent2D extent, VkFormat format) {
        try {
            std::vector<vk::Image> destImages;
            destImages.reserve(destFds.size());

            for (size_t index = 0; index < destFds.size(); ++index)
                destImages.emplace_back(vk, extent, format,
                    destinationExchangeImageUsage, destFds.take());

            return destImages;
        } catch (const std::exception& e) {
            throw backend::error("Unable to import destination images", e);
        }
    }
    /// create a black image
    vk::Image createBlackImage(const vk::Vulkan& vk) {
        try {
            return{vk,
                { .width = 4, .height = 4 }, VK_FORMAT_R8G8B8A8_UNORM,
                backend::blackImageUsage
            };
        } catch (const std::exception& e) {
            throw backend::error("Unable to create black image", e);
        }
    }
    /// import timeline semaphore
    vk::TimelineSemaphore importTimelineSemaphore(const vk::Vulkan& vk, int syncFd) {
        try {
            return{vk, 0, syncFd};
        } catch (const std::exception& e) {
            throw backend::error("Unable to import timeline semaphore", e);
        }
    }
    /// create prepass semaphore
    vk::TimelineSemaphore createPrepassSemaphore(const vk::Vulkan& vk) {
        try {
            return{vk, 0};
        } catch (const std::exception& e) {
            throw backend::error("Unable to create prepass semaphore", e);
        }
    }
    /// the source images: imported from descriptors, or borrowed from the application's device
    std::pair<vk::Image, vk::Image> exchangeSourceImages(const vk::Vulkan& vk,
            const ContextExchange& exchange, VkExtent2D extent, VkFormat format) {
        if (!exchange.attached)
            return importSourceImages(vk, *exchange.sourceFds, extent, format);
        try {
            return {
                vk::Image(vk, exchange.sources.first, extent, format, sourceExchangeImageUsage),
                vk::Image(vk, exchange.sources.second, extent, format, sourceExchangeImageUsage)
            };
        } catch (const std::exception& e) {
            throw backend::error("Unable to borrow source images", e);
        }
    }
    /// the output images: imported from descriptors, or borrowed from the application's device
    std::vector<vk::Image> exchangeDestinationImages(const vk::Vulkan& vk,
            const ContextExchange& exchange, VkExtent2D extent, VkFormat format) {
        if (!exchange.attached)
            return importDestinationImages(vk, *exchange.destFds, extent, format);
        try {
            std::vector<vk::Image> destImages;
            destImages.reserve(exchange.destinations.size());
            for (const VkImage image : exchange.destinations)
                destImages.emplace_back(vk, image, extent, format, destinationExchangeImageUsage);
            return destImages;
        } catch (const std::exception& e) {
            throw backend::error("Unable to borrow destination images", e);
        }
    }
    /// the timeline: imported from a descriptor, or borrowed from the application's device
    vk::TimelineSemaphore exchangeTimelineSemaphore(const vk::Vulkan& vk, const ContextExchange& exchange) {
        if (!exchange.attached)
            return importTimelineSemaphore(vk, exchange.syncFd->take());
        try {
            return vk::TimelineSemaphore(exchange.timeline);
        } catch (const std::exception& e) {
            throw backend::error("Unable to borrow timeline semaphore", e);
        }
    }
    /// output count of an exchange (the descriptors' count is unchanged by importing them)
    size_t exchangeDestinationCount(const ContextExchange& exchange) {
        return exchange.attached ? exchange.destinations.size() : exchange.destFds->size();
    }
    size_t exchangeOutputCapacity(const ContextExchange& exchange) {
        const size_t count = exchangeDestinationCount(exchange);
        if (exchange.outputSets == 0 || count % exchange.outputSets != 0)
            throw backend::error("Destination count must divide evenly into nonzero output sets");
        return count / exchange.outputSets;
    }
    /// create one fence per in-flight batch slot
    std::vector<vk::Fence> createCmdbufFences(const vk::Vulkan& vulkan, const size_t count) {
        std::vector<vk::Fence> fences;
        fences.reserve(count);
        for (size_t i = 0; i < count; ++i)
            fences.emplace_back(vulkan);
        return fences;
    }
    /// create context data
    bool usesHighPrecisionModel(const FrameEncoding encoding) {
        return encoding != FrameEncoding::Sdr8;
    }

    VkFormat transportFormat(const FrameEncoding encoding) {
        if (encoding == FrameEncoding::Sdr8)
            return VK_FORMAT_R8G8B8A8_UNORM;
        return VK_FORMAT_R16G16B16A16_SFLOAT;
    }

    std::optional<std::pair<vk::Image, vk::Image>> createWorkingSourceImages(
            const Ctx& ctx, const VkExtent2D extent, const FrameEncoding encoding) {
        if (!requiresPqConversion(encoding))
            return std::nullopt;

        return std::make_optional(std::pair{
            vk::Image(ctx.vk, extent, ctx.imageMemoryPool, VK_FORMAT_R16G16B16A16_SFLOAT),
            vk::Image(ctx.vk, extent, ctx.imageMemoryPool, VK_FORMAT_R16G16B16A16_SFLOAT)
        });
    }

    std::optional<std::vector<vk::Image>> createWorkingDestImages(
            const Ctx& ctx, const VkExtent2D extent,
            const FrameEncoding encoding, const size_t count) {
        if (!requiresPqConversion(encoding))
            return std::nullopt;

        std::vector<vk::Image> images;
        images.reserve(count);
        for (size_t i = 0; i < count; ++i)
            images.emplace_back(ctx.vk, extent, ctx.imageMemoryPool, VK_FORMAT_R16G16B16A16_SFLOAT);
        return images;
    }

    const std::pair<vk::Image, vk::Image>& selectModelSourceImages(
            const std::pair<vk::Image, vk::Image>& transportImages,
            const std::optional<std::pair<vk::Image, vk::Image>>& workingImages) {
        return workingImages ? *workingImages : transportImages;
    }

    const std::vector<vk::Image>& selectModelDestImages(
            const std::vector<vk::Image>& transportImages,
            const std::optional<std::vector<vk::Image>>& workingImages) {
        return workingImages ? *workingImages : transportImages;
    }

    std::optional<ColorConversion> createSourceColorConversion(
            const Ctx& ctx, const InstanceImpl& instance,
            const std::pair<vk::Image, vk::Image>& transportImages,
            const std::optional<std::pair<vk::Image, vk::Image>>& workingImages) {
        if (!workingImages)
            return std::nullopt;
        return std::optional<ColorConversion>(std::in_place,
            ctx, instance.opticalFlowShaders()
                ? instance.opticalFlowShaders()->pqToScRgb : ctx.shaders->hdr10_pq_to_scrgb,
            transportImages, workingImages.value()
        );
    }

    std::optional<ColorConversion> createDestColorConversion(
            const Ctx& ctx, const InstanceImpl& instance,
            const std::optional<std::vector<vk::Image>>& workingImages,
            const std::vector<vk::Image>& transportImages) {
        if (!workingImages)
            return std::nullopt;
        return std::optional<ColorConversion>(std::in_place,
            ctx, instance.opticalFlowShaders()
                ? instance.opticalFlowShaders()->scRgbToPq : ctx.shaders->scrgb_to_hdr10_pq,
            workingImages.value(), transportImages
        );
    }

    Ctx createCtx(const InstanceImpl& instance, VkExtent2D extent,
            const FrameEncoding encoding, float flow, bool perf, size_t count, uint32_t outputSets) {
        const auto& vk = instance.getVulkan();
        const auto& shaders = instance.getShaderRegistry();

        const bool optical = instance.opticalFlowShaders().has_value();
        if (optical) {
            flow = 1.0F;
            perf = false;
        }
        const bool conversion = requiresPqConversion(encoding);
        const size_t extraSets = outputSets - 1;
        const size_t extraModelOutputs = conversion ? 0 : count * extraSets;
        const size_t extraEncoders = conversion ? count * extraSets : 0;
        const size_t extraEvidenceSets = extraModelOutputs != 0 ? extraSets : 0;
        auto limits = optical ? vk::Limits{
            // Each extra model output needs plain and HUD sets in two phases.
            .sets = static_cast<uint32_t>(56 + 5 * count + 4 * extraModelOutputs),
            .uniform_buffers = static_cast<uint32_t>(18 + 4 * (count + extraModelOutputs)),
            .samplers = static_cast<uint32_t>(76 + 9 * count + 8 * extraModelOutputs),
            // The first output of each set also binds the HUD evidence images.
            .sampled_images = static_cast<uint32_t>(116 + 29 * count + 28 * extraModelOutputs + 2 * extraEvidenceSets),
            .storage_images = static_cast<uint32_t>(74 + 7 * count + 6 * extraModelOutputs + 12 * extraEvidenceSets),
        } : backend::calculateDescriptorPoolLimits(count, perf, conversion);
        if (optical && useSleetFlow(encoding, count, extent.width, extent.height, vk.sleetEnabled())) {
            // Each source phase binds fit, relight, midpoint, timed and HUD restore per destination.
            const auto destinations = static_cast<uint32_t>(count) * outputSets;
            limits = vk::Limits{
                .sets = 54u + 10u * destinations,
                .uniform_buffers = 24u + 8u * destinations,
                .samplers = 102u + 16u * destinations,
                .sampled_images = 162u + 42u * destinations,
                // HUD detection also initializes both cleaned sources and the matte in each phase.
                .storage_images = 82u + 10u * destinations,
            };
        }
        if (!optical) {
            // Each extra Lossless output needs only the two Generate descriptor sets.
            const auto extraGenerateSets = static_cast<uint32_t>(2 * extraModelOutputs);
            limits.sets += extraGenerateSets;
            limits.uniform_buffers += extraGenerateSets;
            limits.samplers += 2 * extraGenerateSets;
            limits.sampled_images += 5 * extraGenerateSets;
            limits.storage_images += extraGenerateSets;
        }
        limits.sets += static_cast<uint32_t>(extraEncoders);
        limits.samplers += static_cast<uint32_t>(extraEncoders);
        limits.sampled_images += static_cast<uint32_t>(extraEncoders);
        limits.storage_images += static_cast<uint32_t>(extraEncoders);
        try {
            std::vector<vk::Buffer> constantBuffers{};
            constantBuffers.reserve(count);

            for (size_t i = 0; i < count; ++i)
                constantBuffers.emplace_back(vk,
                    backend::getDefaultConstantBuffer(
                        i, count, usesHdrModel(encoding), flow
                    )
                );

            return {
                .vk = std::ref(vk),
                .shaders = shaders ? &*shaders : nullptr,
                .imageMemoryPool{std::make_shared<vk::ImageMemoryPool>(vk)},
                .pool{vk, limits},
                .constantBuffer{vk, backend::getDefaultConstantBuffer(
                    0, 1, usesHdrModel(encoding), flow
                )},
                .constantBuffers{std::move(constantBuffers)},
                .bnbSampler{vk, VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_BORDER, VK_COMPARE_OP_NEVER, false},
                .bnwSampler{vk, VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_BORDER, VK_COMPARE_OP_NEVER, true},
                .eabSampler{vk, VK_SAMPLER_ADDRESS_MODE_CLAMP_TO_EDGE, VK_COMPARE_OP_ALWAYS, false},
                .sourceExtent = extent,
                .flowExtent = VkExtent2D {
                    .width = static_cast<uint32_t>(static_cast<float>(extent.width) / flow),
                    .height = static_cast<uint32_t>(static_cast<float>(extent.height) / flow)
                },
                .highPrecision = usesHighPrecisionModel(encoding),
                .hdr = usesHdrModel(encoding),
                .flow = flow,
                .perf = perf,
                .count = count
            };
        } catch (const std::exception& e) {
            throw backend::error("Unable to create context", e);
        }
    }
}

ContextImpl::LosslessPrepass::LosslessPrepass(
        const Ctx& ctx, const std::pair<vk::Image, vk::Image>& sources)
    :
        mipmaps(ctx, sources),
        alpha0{
            Alpha0(ctx, mipmaps.getImages().at(0)),
            Alpha0(ctx, mipmaps.getImages().at(1)),
            Alpha0(ctx, mipmaps.getImages().at(2)),
            Alpha0(ctx, mipmaps.getImages().at(3)),
            Alpha0(ctx, mipmaps.getImages().at(4)),
            Alpha0(ctx, mipmaps.getImages().at(5)),
            Alpha0(ctx, mipmaps.getImages().at(6))
        },
        alpha1{
            Alpha1(ctx, alphaHistoryCounts.at(0), alpha0.at(0).getImages()),
            Alpha1(ctx, alphaHistoryCounts.at(1), alpha0.at(1).getImages()),
            Alpha1(ctx, alphaHistoryCounts.at(2), alpha0.at(2).getImages()),
            Alpha1(ctx, alphaHistoryCounts.at(3), alpha0.at(3).getImages()),
            Alpha1(ctx, alphaHistoryCounts.at(4), alpha0.at(4).getImages()),
            Alpha1(ctx, alphaHistoryCounts.at(5), alpha0.at(5).getImages()),
            Alpha1(ctx, alphaHistoryCounts.at(6), alpha0.at(6).getImages())
        },
        beta0(ctx, alpha1.at(0).getImages()),
        beta1(ctx, beta0.getImages(), alpha0.at(0).getImages()) {}

ContextImpl::ContextImpl(const InstanceImpl& instance,
            ls::FileDescriptorScope& sourceFds, ls::FileDescriptorScope& destFds,
            ls::FileDescriptorScope& syncFd, VkExtent2D extent, const FrameEncoding encoding, float flow, bool perf,
            uint32_t outputSets) :
        ContextImpl(instance, ContextExchange{.sourceFds = &sourceFds, .destFds = &destFds, .syncFd = &syncFd,
            .outputSets = outputSets},
            extent, encoding, flow, perf) {}

ContextImpl::ContextImpl(const InstanceImpl& instance, const ContextExchange& exchange,
            VkExtent2D extent, const FrameEncoding encoding, float flow, bool perf) :
        attached(exchange.attached),
        commandPool(instance.commandPool()),
        commandPoolLock(&instance.commandPoolLock()),
        outputSets(exchange.outputSets),
        capacity(exchangeOutputCapacity(exchange)),
        sourceImages(exchangeSourceImages(instance.getVulkan(), exchange,
            extent, transportFormat(encoding))),
        destImages(exchangeDestinationImages(instance.getVulkan(), exchange,
            extent, transportFormat(encoding))),
        blackImage(instance.opticalFlowShaders() ? std::nullopt
            : std::optional{createBlackImage(instance.getVulkan())}),
        syncSemaphore(exchangeTimelineSemaphore(instance.getVulkan(), exchange)),
        prepassSemaphore(createPrepassSemaphore(instance.getVulkan())),
        cmdbufs(exchangeDestinationCount(exchange) + 1),
        cmdbufFences(createCmdbufFences(instance.getVulkan(), inFlightDepth)),
        ctx(createCtx(instance, extent, encoding, flow, perf, capacity, outputSets)),
        workingSourceImages(createWorkingSourceImages(ctx, extent, encoding)),
        workingDestImages(createWorkingDestImages(
            ctx, extent, encoding, capacity
        )),
        sourceColorConversion(createSourceColorConversion(
            ctx, instance, sourceImages, workingSourceImages
        )),
        destColorConversion(createDestColorConversion(
            ctx, instance, workingDestImages, destImages
        )) {
    const auto& modelSourceImages = selectModelSourceImages(
        this->sourceImages, this->workingSourceImages
    );
    const auto& modelDestImages = selectModelDestImages(
        this->destImages, this->workingDestImages
    );

    if (const auto& shaders = instance.opticalFlowShaders()) {
        // The two weight bindings replace the support and aggregate constants in each phase.
        const char* setting = std::getenv("FGVK_LOCAL_FLOW");
        const bool enabled = !setting || std::string_view(setting) != "0";
        this->opticalFlow.emplace(ctx, *shaders, modelSourceImages, modelDestImages,
            useLocalFlow(encoding, capacity, enabled),
            useSleetFlow(encoding, capacity, extent.width, extent.height, instance.getVulkan().sleetEnabled()));
    } else {
        this->lossless.emplace(ctx, modelSourceImages);
        // Generated outputs run sequentially on the same compute queue. Keep
        // descriptors/uniforms per output, but share the intermediate images.
        // Compute dependencies order the previous readers and writers.
        // build main passes
        for (size_t i = 0; i < capacity; ++i) {
            auto& pass = this->passes.emplace_back();

            pass.gamma0.reserve(7);
            pass.gamma1.reserve(7);
            pass.delta0.reserve(3);
            pass.delta1.reserve(3);
            for (size_t j = 0; j < 7; j++) {
                if (j == 0) { // first pass has no prior data
                    pass.gamma0.emplace_back(ctx, i,
                        this->lossless->alpha1.at(6 - j).getImages(),
                        *this->blackImage,
                        i == 0 ? nullptr : &this->passes.front().gamma0.at(j)
                    );
                    pass.gamma1.emplace_back(ctx, i,
                        pass.gamma0.at(j).getImages(),
                        this->lossless->alpha0.at(6 - j).getImages(),
                        *this->blackImage,
                        this->lossless->beta1.getImages().at(5),
                        i == 0 ? nullptr : &this->passes.front().gamma1.at(j)
                    );
                } else { // other passes use prior data
                    pass.gamma0.emplace_back(ctx, i,
                        this->lossless->alpha1.at(6 - j).getImages(),
                        pass.gamma1.at(j - 1).getImage(),
                        i == 0 ? nullptr : &this->passes.front().gamma0.at(j)
                    );
                    pass.gamma1.emplace_back(ctx, i,
                        pass.gamma0.at(j).getImages(),
                        this->lossless->alpha0.at(6 - j).getImages(),
                        pass.gamma1.at(j - 1).getImage(),
                        this->lossless->beta1.getImages().at(6 - j),
                        i == 0 ? nullptr : &this->passes.front().gamma1.at(j)
                    );
                }

                if (j == 4) { // first special pass has no prior data
                    pass.delta0.emplace_back(ctx, i,
                        this->lossless->alpha1.at(6 - j).getImages(),
                        pass.gamma0.at(j).getImages(),
                        pass.gamma1.at(j).getTempImages0(),
                        *this->blackImage,
                        pass.gamma1.at(j - 1).getImage()
                    );
                    pass.delta1.emplace_back(ctx, i,
                        pass.gamma0.at(j).getImages(),
                        pass.gamma1.at(j).getTempImages0(),
                        pass.gamma1.at(j).getTempImages1(),
                        *this->blackImage,
                        this->lossless->beta1.getImages().at(6 - j),
                        *this->blackImage,
                        i == 0 ? nullptr : &this->passes.front().delta1.at(j - 4),
                        this->lossless->alpha0.at(7 - j).getTemporaryImages0(),
                        this->lossless->alpha0.at(7 - j).getTemporaryImages1()
                    );
                } else if (j > 4) { // further passes do
                    pass.delta0.emplace_back(ctx, i,
                        this->lossless->alpha1.at(6 - j).getImages(),
                        pass.gamma0.at(j).getImages(),
                        pass.gamma1.at(j).getTempImages0(),
                        pass.delta1.at(j - 5).getImage0(),
                        pass.gamma1.at(j - 1).getImage()
                    );
                    pass.delta1.emplace_back(ctx, i,
                        pass.gamma0.at(j).getImages(),
                        pass.gamma1.at(j).getTempImages0(),
                        pass.gamma1.at(j).getTempImages1(),
                        pass.delta1.at(j - 5).getImage0(),
                        this->lossless->beta1.getImages().at(6 - j),
                        pass.delta1.at(j - 5).getImage1(),
                        i == 0 ? nullptr : &this->passes.front().delta1.at(j - 4),
                        this->lossless->alpha0.at(7 - j).getTemporaryImages0(),
                        this->lossless->alpha0.at(7 - j).getTemporaryImages1()
                    );
                }
            }

            const size_t modelSets = modelDestImages.size() / capacity;
            pass.generate.reserve(modelSets);
            for (size_t set = 0; set < modelSets; ++set) {
                pass.generate.emplace_back(ctx, i,
                    modelSourceImages,
                    pass.gamma1.at(6).getImage(),
                    pass.delta1.at(2).getImage0(),
                    pass.delta1.at(2).getImage1(),
                    modelDestImages.at(set * capacity + i)
                );
            }
        }

    }

    if (!this->attached)
        this->initializeImages();

    this->constantBufferTimestamps.reserve(this->ctx.constantBuffers.size());
    for (size_t i = 0; i < this->ctx.constantBuffers.size(); ++i) {
        this->constantBufferTimestamps.push_back(
            backend::getDefaultConstantBuffer(
                i, this->ctx.constantBuffers.size(),
                this->ctx.hdr, this->ctx.flow
            ).timestamp
        );
    }
}

void ContextImpl::initializeImages() {
    // initialize all images
    std::vector<VkImage> images{};
    // An attached source holds the caller's copy for the first batch: an UNDEFINED transition here would discard it.
    if (!this->attached) {
        images.push_back(this->sourceImages.first.handle());
        images.push_back(this->sourceImages.second.handle());
    }
    for (const auto& image : this->destImages)
        images.push_back(image.handle());
    if (this->workingSourceImages) {
        images.push_back(this->workingSourceImages->first.handle());
        images.push_back(this->workingSourceImages->second.handle());
    }
    if (this->workingDestImages) {
        for (const auto& image : *this->workingDestImages)
            images.push_back(image.handle());
    }
    if (this->opticalFlow) {
        this->opticalFlow->prepare(images);
    } else {
        this->lossless->mipmaps.prepare(images);
        for (size_t i = 0; i < 7; ++i) {
            this->lossless->alpha0.at(i).prepare(images);
            this->lossless->alpha1.at(i).prepare(images);
        }
        this->lossless->beta0.prepare(images);
        this->lossless->beta1.prepare(images);
    }

    // Every output references the same scratch images: initialize once.
    if (!this->passes.empty()) {
        const auto& pass = this->passes.front();
        for (size_t i = 0; i < 7; ++i) {
            pass.gamma0.at(i).prepare(images);
            pass.gamma1.at(i).prepare(images);

            if (i < 4) continue;
            pass.delta1.at(i - 4).prepare(images);
        }
    }

    std::vector<vk::Barrier> barriers{};
    barriers.reserve(images.size());

    for (const auto& image : images) {
        barriers.emplace_back(vk::Barrier {
            .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
            .oldLayout = VK_IMAGE_LAYOUT_UNDEFINED,
            .newLayout = VK_IMAGE_LAYOUT_GENERAL,
            .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
            .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
            .image = image,
            .subresourceRange = {
                .aspectMask = VK_IMAGE_ASPECT_COLOR_BIT,
                .levelCount = 1,
                .layerCount = 1
            }
        });
    }

    const vk::CommandBuffer cmdbuf = this->newCommandBuffer();
    cmdbuf.begin(ctx.vk);
    if (this->opticalFlow) {
        // Order initial layout transitions before the transfer clears and the first compute passes.
        for (auto& barrier : barriers)
            barrier.dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT | VK_ACCESS_SHADER_READ_BIT | VK_ACCESS_SHADER_WRITE_BIT;
        ctx.vk.get().df().CmdPipelineBarrier(cmdbuf.handle(), VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT,
            VK_PIPELINE_STAGE_TRANSFER_BIT | VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, 0, 0, nullptr, 0, nullptr,
            static_cast<uint32_t>(barriers.size()), barriers.data());
        this->opticalFlow->initialize(ctx.vk, cmdbuf.handle());
    } else {
        cmdbuf.insertBarriers(ctx.vk, barriers);
    }
    if (this->blackImage)
        backend::initializeBlackImage(ctx.vk.get().df(), cmdbuf.handle(), this->blackImage->handle());
    // The exporter may overwrite either source before the first scheduled
    // frame. Leave both aliases in the documented external GENERAL state.
    if (!this->attached) {
        for (const auto image : {this->sourceImages.first.handle(), this->sourceImages.second.handle()})
            vk::releaseExternalImage(ctx.vk, cmdbuf.handle(), image, 0,
                VK_PIPELINE_STAGE_ALL_COMMANDS_BIT);
    }
    cmdbuf.end(ctx.vk);
    cmdbuf.submit(ctx.vk); // wait for completion
    this->imagesInitialized = true;
}

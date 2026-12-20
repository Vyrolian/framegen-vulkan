/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "swapchain/swapchain.hpp"
#include "present_diagnostics.hpp"
#include "swapchain/present/internal.hpp"
#include "swapchain/dmabuf_policy.hpp"
#include "fgvk-common/helpers/errors.hpp"
#include "fgvk-common/helpers/file_descriptors.hpp"

#include <algorithm>
#include <array>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <exception>
#include <functional>
#include <iostream>
#include <optional>
#include <span>
#include <sstream>
#include <string_view>
#include <utility>
#include <vector>

#include <vulkan/vulkan_core.h>

using namespace fgvk;
using namespace fgvk::layer;

namespace {
    using DiagnosticsClock = present_diagnostics::Clock;
    constexpr auto privateResourceDrainBudget =
        std::chrono::milliseconds(50);
}

void Swapchain::ensureFrameGenerationExecutionResources(
        const vk::Vulkan& vk) {
    // These objects are WSI-facing and intentionally remain stable while the
    // full-resolution images and backend context are replaced. Preallocating
    // render slots avoids retiring binary semaphores that may still be
    // referenced by a previously queued presentation.
    while (this->renderSlots.size() < renderSlotDepth) {
        auto& slot = this->renderSlots.emplace_back(RenderSlot{
            .sourceCopy = vk::CommandBuffer(vk),
            .fence = vk::Fence(vk),
        });
        while (slot.passes.size() < GeneratedFramePlan::capacity) {
            slot.passes.emplace_back(RenderPass{
                .commandBuffer = vk::CommandBuffer(vk),
                .acquireSemaphore = vk::Semaphore(vk),
            });
        }
    }
    const size_t semaphoreFrames = std::max(
        this->info.images.size(), GeneratedFramePlan::capacity + 2
    );
    while (this->postCopySemaphores.size() < semaphoreFrames) {
        this->postCopySemaphores.emplace_back(
            vk::Semaphore(vk), vk::Semaphore(vk)
        );
    }
}

Swapchain::GeneratedAcquireFence::GeneratedAcquireFence(const vk::Vulkan& vk)
    : fence(vk), probe{fence.handle(), vk.df().GetFenceStatus, vk.df().ResetFences},
      device(vk.dev()), wait(vk.df().WaitForFences) {}

Swapchain::GeneratedAcquireFence::~GeneratedAcquireFence() {
    // The worker has joined. The acquire fence is ordered after the semaphore
    // used by the copy, so a completed render slot alone does not prove it idle.
    if (probe.used && probe.status(device, probe.fence) == VK_NOT_READY)
        static_cast<void>(wait(device, 1, &probe.fence, VK_TRUE, UINT64_MAX));
}

// Record the worker copies once per slot, output and lower image.
bool Swapchain::recordGeneratedCopies(const vk::Vulkan& vk, size_t slotIndex, size_t pass) {
    if (pass >= this->generatedCapacity()) return false;
    auto& slot = this->renderSlots.at(slotIndex);
    RenderPass& renderPass = slot.passes.at(pass);
    if (renderPass.stagingCopy && renderPass.generatedCopies.size() == this->info.images.size()) return true;
    if (this->destinationImages.empty() ||
            this->info.images.size() > DeferredPresent::maxCopyImages)
        return false;
    // Diagnostic output split: timestamp pairs around staging and the first worker copy. Created once per slot.
    // A failure leaves the copies untimed, as they are without the split gate.
    if (pass == 0 && present_diagnostics::pacingGpuSplitProfileEnabled() && this->pacingProfile && !slot.outputQueries) {
        try {
            slot.outputQueries = std::make_unique<vk::TimestampQueryPool>(vk, 4);
        } catch (const std::exception& error) {
            present_diagnostics::reportPacingGpuSplitUnavailable("output-queries", error.what());
        } catch (...) {
            present_diagnostics::reportPacingGpuSplitUnavailable("output-queries", "unknown error");
        }
    }
    vk::TimestampQueryPool* const outputTimer = pass == 0 ? slot.outputQueries.get() : nullptr;
    try {
        const auto& destination = this->destinationImage(slotIndex, pass);
        const auto owner = this->internalPresent ? this->internalPresent->keepAlive : nullptr;
        const auto origin = this->info.surfaceOrigin;
        const auto transfer = owner && owner->generatedPool() && this->info.outputQueue
            ? generatedTransfer(this->colorPipeline.exchangeFormat, this->info.format,
                origin == SurfaceOrigin::Xcb || origin == SurfaceOrigin::Xlib,
                this->attachedGeneration(), this->configuredFixedGeneratedFrames)
            : GeneratedTransfer::Graphics;
        if (transfer == GeneratedTransfer::StageBgra) {
            try {
                renderPass.stagedBgra.emplace(vk, destination.getExtent(), this->info.format,
                    VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_TRANSFER_DST_BIT,
                    std::nullopt, std::nullopt, nullptr, this->info.deferredPresentQueue->realCopyFamily);
            } catch (const std::exception& error) {
                std::cerr << "framegen-vulkan: BGRA staging unavailable: " << error.what() << '\n';
            }
        }
        const bool computeCopy = transfer == GeneratedTransfer::Direct || renderPass.stagedBgra.has_value();
        if (!computeCopy && this->info.deferredPresentQueue && this->info.deferredPresentQueue->computeOnly()) return false;
        renderPass.staged.emplace(vk);
        renderPass.copied.emplace(vk);
        renderPass.stagingCopy.emplace(vk);
        {
            const auto& command = *renderPass.stagingCopy;
            command.begin(vk, 0);
            // This game-queue ordering point waits for the backend timeline value.
            // The staged signal orders the reset before the worker copies' timestamps.
            if (outputTimer) {
                outputTimer->reset(command.handle());
                outputTimer->write(command.handle(), VK_PIPELINE_STAGE_TRANSFER_BIT, 2);
            }
            if (renderPass.stagedBgra) {
                // The slot fence covers the worker read. The staged semaphore
                // orders the conversion before the worker's transfer.
                const auto source = destination.handle();
                const auto target = renderPass.stagedBgra->handle();
                using present_detail::barrierHelper;
                const std::array before{
                    barrierHelper(source, 0, VK_ACCESS_TRANSFER_READ_BIT,
                        VK_IMAGE_LAYOUT_GENERAL, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL),
                    barrierHelper(target, 0, VK_ACCESS_TRANSFER_WRITE_BIT,
                        VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL),
                };
                const std::array after{
                    barrierHelper(source, VK_ACCESS_TRANSFER_READ_BIT, 0,
                        VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, VK_IMAGE_LAYOUT_GENERAL),
                    barrierHelper(target, VK_ACCESS_TRANSFER_WRITE_BIT, 0,
                        VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, VK_IMAGE_LAYOUT_GENERAL),
                };
                command.blitImage(vk, before, {source, target}, destination.getExtent(), after);
            }
            if (outputTimer) outputTimer->write(command.handle(), VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 3);
            command.end(vk);
        }

        std::vector<vk::CommandBuffer> copies;
        copies.reserve(this->info.images.size());
        for (const VkImage swapchainImage : this->info.images) {
            copies.emplace_back(vk, computeCopy ? owner->generatedPool() : vk.cmdpool());
            const auto& command = copies.back();
            command.begin(vk, 0);
            if (outputTimer) outputTimer->write(command.handle(), VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, 0);
            if (computeCopy) {
                const auto source = renderPass.stagedBgra ? renderPass.stagedBgra->handle() : destination.handle();
                owner->recordGeneratedTransfer(command.handle(), source, swapchainImage);
                if (outputTimer) outputTimer->write(command.handle(), VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 1);
                command.end(vk);
                continue;
            }
            // The graphics path handles format conversion and external ownership.
            vk::acquireExternalImage(vk, command.handle(), destination.handle(),
                VK_ACCESS_TRANSFER_READ_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT,
                vk::sharedImageOwnership(this->attachedGeneration(), vk.queueFamilyIndex()));
            const std::array preBarriers{
                present_detail::barrierHelper(destination.handle(),
                    VK_ACCESS_NONE,
                    VK_ACCESS_TRANSFER_READ_BIT,
                    VK_IMAGE_LAYOUT_GENERAL,
                    VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL
                ),
                present_detail::barrierHelper(swapchainImage,
                    VK_ACCESS_NONE,
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                    VK_IMAGE_LAYOUT_UNDEFINED,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL
                ),
            };
            const std::array postBarriers{
                present_detail::barrierHelper(swapchainImage,
                    VK_ACCESS_TRANSFER_WRITE_BIT,
                    VK_ACCESS_MEMORY_READ_BIT,
                    VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL,
                    VK_IMAGE_LAYOUT_PRESENT_SRC_KHR
                ),
            };
            command.blitImage(vk, preBarriers,
                {destination.handle(), swapchainImage},
                destination.getExtent(), postBarriers);
            if (outputTimer) outputTimer->write(command.handle(), VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 1);
            command.end(vk);
        }
        renderPass.generatedCopies = std::move(copies);
        renderPass.generatedOwner = computeCopy ? owner : nullptr;
        if (this->info.outputQueue && present_diagnostics::pacingProfileEnabled()) {
            std::ostringstream line;
            line << "framegen-vulkan: present diagnostics: operation=queue-generated-copy context="
                 << this->diagnosticsState.contextId << " slot=" << slotIndex << " compute=" << computeCopy
                 << " format=" << this->info.format << " exchange=" << this->colorPipeline.exchangeFormat
                 << " attached=" << this->attachedGeneration() << " queue="
                 << (computeCopy ? this->info.deferredPresentQueue->realCopyQueue : this->info.deferredPresentQueue->queue) << '\n';
            present_diagnostics::writePacingProfileRecords(line.str());
        }
        static const bool acquireProbe = [] {
            const auto* value = std::getenv("FGVK_PACING_PROFILE_ACQUIRE_FENCE");
            return value && std::string_view(value) == "1";
        }();
        if (acquireProbe && outputTimer && this->info.surfaceOrigin == SurfaceOrigin::Wayland &&
                !renderPass.acquireFence) {
            try {
                renderPass.acquireFence = std::make_unique<GeneratedAcquireFence>(vk);
            } catch (const std::exception& error) {
                present_diagnostics::reportPacingGpuSplitUnavailable("generated-acquire-fence", error.what());
            }
        }
        return true;
    } catch (...) {
        renderPass.generatedCopies.clear();
        renderPass.generatedOwner.reset();
        renderPass.stagingCopy.reset();
        renderPass.stagedBgra.reset();
        renderPass.staged.reset();
        renderPass.copied.reset();
        return false;
    }
}

void Swapchain::initializeGpuPacingProfile(backend::Instance& backend,
        backend::Context& context) noexcept {
    // Split boundaries are independent of the drained GPU profile: the backend
    // enables only its non-draining state and the context's own fence reads. They
    // run for the diagnostics log, and for the GPU release of low_latency (L5).
    // Retaining every completed sample is the log's alone.
    const bool diagnostics = this->pacingProfile && present_diagnostics::pacingGpuSplitProfileEnabled();
    try {
        backend.enableSplitProfile(context, diagnostics);
    } catch (const std::exception& error) {
        present_diagnostics::reportPacingGpuSplitUnavailable("queries", error.what());
    }
    // GP1 per-step timestamps: diagnostics only, and only on top of the split profile enabled above.
    if (diagnostics && present_diagnostics::pacingGpuPassProfileEnabled()) {
        try {
            backend.enablePassStepProfile(context);
        } catch (const std::exception& error) {
            std::cerr << "framegen-vulkan: GPU pass-step profile unavailable; reason=query-initialization; "
                      << error.what() << '\n';
        }
    }
    if (!this->pacingProfile || !present_diagnostics::pacingGpuProfileEnabled()) return;
    try {
        backend.enableFrameProfiling(context, true);
    } catch (const std::exception& error) {
        std::cerr << "framegen-vulkan: GPU pacing profile unavailable; reason=query-initialization; "
                  << error.what() << '\n';
    }
}

Swapchain::FrameGenerationResources
Swapchain::buildFrameGenerationResources(const vk::Vulkan& vk,
        const SwapchainColorPipeline& pipeline,
        const ls::GameConf& resourceProfile) {
    if (!this->instance)
        throw ls::error("the frame-generation backend is unavailable");
    if (!pipeline.generationSupported)
        throw ls::error("the colour pipeline does not support frame generation");

    auto& backendInstance = *this->instance;
    const VkExtent2D extent = this->info.extent;
    std::vector<int> sourceFds(2, -1);
    ls::FileDescriptorScope sourceScope{sourceFds};
    const size_t destinationCount = renderSlotDepth * generatedFrameCapacityForProfile(resourceProfile);
    std::vector<int> destinationFds(destinationCount, -1);
    ls::FileDescriptorScope destinationScope{destinationFds};
    FrameGenerationResources resources;
    if (backendInstance.attached()) {
        // FI1: images and timeline on the application's device, no export. The attached context needs no makeLeaking.
        resources.sourceImages.reserve(2);
        for (size_t i = 0; i < 2; ++i) {
            resources.sourceImages.emplace_back(vk,
                extent, pipeline.exchangeFormat,
                backend::sourceExchangeImageUsage);
        }
        resources.destinationImages.reserve(destinationCount);
        for (size_t i = 0; i < destinationCount; ++i) {
            resources.destinationImages.emplace_back(vk,
                extent, pipeline.exchangeFormat,
                backend::destinationExchangeImageUsage, std::nullopt, std::nullopt, nullptr,
                this->info.outputQueue && this->info.deferredPresentQueue &&
                    this->info.deferredPresentQueue->realCopyQueue &&
                    pipeline.exchangeFormat == this->info.format && this->info.format == VK_FORMAT_R8G8B8A8_UNORM
                    ? this->info.deferredPresentQueue->realCopyFamily : VK_QUEUE_FAMILY_IGNORED);
        }
        resources.syncSemaphore.emplace(vk, 0);
        std::vector<VkImage> destinations;
        destinations.reserve(destinationCount);
        for (const auto& image : resources.destinationImages)
            destinations.push_back(image.handle());
        resources.context = ls::owned_ptr<ls::R<backend::Context>>(
            new ls::R<backend::Context>(backendInstance.openContext(
                std::pair{resources.sourceImages[0].handle(), resources.sourceImages[1].handle()},
                destinations, resources.syncSemaphore->handle(),
                extent.width, extent.height, pipeline.encoding,
                1.0F / ls::effectiveFlowScale(resourceProfile),
                ls::effectivePerformanceMode(resourceProfile), renderSlotDepth
            )),
            [backend = &backendInstance](ls::R<backend::Context>& context) {
                backend->closeContext(context);
            }
        );
        this->initializeGpuPacingProfile(backendInstance, resources.context.get());
        return resources;
    }
    resources.sourceImages.reserve(sourceFds.size());
    resources.destinationImages.reserve(destinationFds.size());
    for (int& fd : sourceFds) {
        resources.sourceImages.emplace_back(vk,
            extent, pipeline.exchangeFormat,
            backend::sourceExchangeImageUsage,
            std::nullopt, &fd);
    }
    for (int& fd : destinationFds) {
        resources.destinationImages.emplace_back(vk,
            extent, pipeline.exchangeFormat,
            backend::destinationExchangeImageUsage,
            std::nullopt, &fd);
    }

    int syncFd{-1};
    ls::FileDescriptorScope syncScope{{&syncFd, 1}};
    resources.syncSemaphore.emplace(vk, 0, std::nullopt, &syncFd);
    resources.context = ls::owned_ptr<ls::R<backend::Context>>(
        new ls::R<backend::Context>(backendInstance.openContext(
            (sourceScope.release(), std::pair{sourceFds[0], sourceFds[1]}),
            (destinationScope.release(), destinationFds),
            (syncScope.release(), syncFd),
            extent.width, extent.height, pipeline.encoding,
            1.0F / ls::effectiveFlowScale(resourceProfile),
            ls::effectivePerformanceMode(resourceProfile), renderSlotDepth
        )),
        [backend = &backendInstance](ls::R<backend::Context>& context) {
            backend->closeContext(context);
        }
    );
    this->initializeGpuPacingProfile(backendInstance, resources.context.get());
    backend::makeLeaking();
    return resources;
}

void Swapchain::commitFrameGenerationResources(
        FrameGenerationResources resources,
        const ls::GameConf& resourceProfile) {
    // Old backend work and application-device copies are proven idle by the
    // caller. The context is declared last in this aggregate and therefore
    // closes before its imported images and shared timeline are destroyed.
    // An overlapped deferred batch may still wait on the retiring timeline.
    // No batch is open here (replacement precedes this frame's admission).
    static_cast<void>(this->completeDeferredPresent(UINT64_MAX));
    FrameGenerationResources retiring;
    retiring.sourceImages = std::move(this->sourceImages);
    retiring.destinationImages = std::move(this->destinationImages);
    // D7c: the retiring timeline is destroyed with `retiring`; the stall probe must not read it.
    present_diagnostics::forgetFgTimeline(this->diagnosticsState.contextId);
    retiring.syncSemaphore = std::move(this->syncSemaphore);
    retiring.context = std::move(this->ctx);

    this->sourceImages = std::move(resources.sourceImages);
    this->destinationImages = std::move(resources.destinationImages);
    this->syncSemaphore = std::move(resources.syncSemaphore);
    this->ctx = std::move(resources.context);
    applyFrameGenerationResourceProfile(this->profile, resourceProfile);

    this->frameState.backendTimelineIndex = 1;
    this->frameState.backendFrameIndex = 0;
    // The predictor's batch indices and the previous batch end belong to the replaced context.
    this->resetGpuRelease();
    this->gpuPreviousArrival.reset();
    this->splitAwaitingRender.clear();
    if (this->pacingProfile) this->pacingProfile->resetBackend();
    for (auto& slot : this->renderSlots) {
        slot.inFlight = false;
        // A pending split read belongs to the retired backend context; drop it rather than read unproven work.
        slot.splitPending = false;
        // Recorded copies name the replaced destination and swapchain images.
        // Release them before the destination images they reference.
        for (auto& pass : slot.passes) {
            pass.generatedCopies.clear();
            pass.generatedOwner.reset();
            pass.stagingCopy.reset();
            pass.stagedBgra.reset();
            pass.staged.reset();
            pass.copied.reset();
        }
        // The output timestamps belong to the copies released above; a pending read is dropped.
        slot.outputPending = false;
        slot.outputQueries.reset();
    }
    this->frameState.sourceReleaseTimelineValue = 0;
    this->frameState.nextSourceReleaseTimelineValue = 0;
    this->recoveryState.backendPending = false;
    this->recoveryState.generatedImageAdmission.reset();
    this->recoveryState.orderedAcquireRecovery.reset();
    this->fixedRefreshBudget.reset();
    this->realFramePacer.reset();
    this->configuredFixedGeneratedFrames = fixedGeneratedFrameCount(
        this->profile.multiplier, this->generatedCapacity()
    );

    this->recoveryState.historyWarmupRemaining = historyWarmupFrameCount;
    this->ensureHistoryWarmup();
}

bool Swapchain::applyPendingFrameGenerationResources(
        const vk::Vulkan& vk) {
    if (!this->frameGenerationTransition.pendingRequest())
        return true;

    const auto now = DiagnosticsClock::now();
    if (this->frameGenerationTransition.beginPreparation(now)) {
        try {
            this->ensureFrameGenerationExecutionResources(vk);
            this->preparedFrameGenerationResources =
                this->buildFrameGenerationResources(
                    vk, this->colorPipeline,
                    this->frameGenerationTransition.value().profile
                );
            this->frameGenerationTransition.prepared();
        } catch (const std::exception& error) {
            this->preparedFrameGenerationResources.reset();
            this->frameGenerationTransition.failed(
                std::chrono::seconds(5), now
            );
            std::cerr << "framegen-vulkan: private frame-generation resource "
                         "transition failed; the previous resources remain "
                         "active and retry is scheduled: "
                      << error.what() << '\n';
            return true;
        }
    }

    if (!this->frameGenerationTransition.draining())
        return true;
    if (!this->preparedFrameGenerationResources)
        return true;

    try {
        if (!this->instance || !this->instance->contextReady(this->ctx.get()))
            return false;
        if (!this->pollRenderSlotsIdle(vk))
            return false;
    } catch (const std::exception& error) {
        std::cerr << "framegen-vulkan: private frame-generation drain poll failed; "
                     "native presentation retained: "
                  << error.what() << '\n';
        return false;
    }

    const auto committedProfile =
        this->frameGenerationTransition.value().profile;
    auto replacement = std::move(*this->preparedFrameGenerationResources);
    this->preparedFrameGenerationResources.reset();
    this->commitFrameGenerationResources(
        std::move(replacement), committedProfile
    );
    // Commits the transition: it cancels the pending request, so the call stays.
    static_cast<void>(this->frameGenerationTransition.committed());

    std::cerr << "framegen-vulkan: frame-generation resources changed live: "
              << "generated_capacity=" << this->generatedCapacity()
              << "; flow_scale=" << ls::effectiveFlowScale(this->profile)
              << "; lighter_model="
              << ls::effectivePerformanceMode(this->profile)
              << "; transition=private-context\n";
    return true;
}

/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "swapchain/internal_images_impl.hpp"
#include "dma_barrier.hpp"
#include "swapchain/present_layout.hpp"
namespace fgvk::layer {

    namespace {
        VkImageMemoryBarrier barrier(const VkImage image,
                const VkAccessFlags srcAccess, const VkAccessFlags dstAccess,
                const VkImageLayout oldLayout, const VkImageLayout newLayout, uint32_t family = 0) {
            auto output = VkImageMemoryBarrier{
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                .srcAccessMask = srcAccess,
                .dstAccessMask = dstAccess,
                .oldLayout = oldLayout,
                .newLayout = newLayout,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .image = image,
                .subresourceRange = {
                    .aspectMask = VK_IMAGE_ASPECT_COLOR_BIT,
                    .baseMipLevel = 0,
                    .levelCount = 1,
                    .baseArrayLayer = 0,
                    .layerCount = 1,
                },
            };
            return dma::external(output, family);
        }
    }

    void InternalSwapchainImages::Impl::viaBuffer(VkCommandBuffer cmd, VkImage source, VkImage target) const {
        constexpr VkImageSubresourceLayers subresource{VK_IMAGE_ASPECT_COLOR_BIT,0,0,1};
        const VkBufferImageCopy copy{
            .imageSubresource = subresource, .imageExtent = {extent.width, extent.height, 1},
        };
        VkBufferMemoryBarrier barrier{
            .sType = VK_STRUCTURE_TYPE_BUFFER_MEMORY_BARRIER,
            .srcAccessMask = VK_ACCESS_TRANSFER_READ_BIT,
            .dstAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT,
            .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
            .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
            .buffer = scratch, .offset = 0, .size = VK_WHOLE_SIZE,
        };
        funcs.CmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT,
            0, 0, nullptr, 1, &barrier, 0, nullptr);
        funcs.CmdCopyImageToBuffer(cmd, source, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, scratch, 1, &copy);
        barrier.srcAccessMask = VK_ACCESS_TRANSFER_WRITE_BIT;
        barrier.dstAccessMask = VK_ACCESS_TRANSFER_READ_BIT;
        funcs.CmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT,
            0, 0, nullptr, 1, &barrier, 0, nullptr);
        funcs.CmdCopyBufferToImage(cmd, scratch, target, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &copy);
    }

    // Records the copy for one application/lower pair on first use. The
    // SIMULTANEOUS_USE flag allows a later submission of the same pair while an
    // earlier execution is still pending, because the copy does not depend on
    // the state of any earlier execution.
    VkCommandBuffer InternalSwapchainImages::Impl::copyCommandFor(const vk::Vulkan& vk,
            const uint32_t applicationIndex, const uint32_t lowerIndex, const bool compute) {
        const size_t pair = static_cast<size_t>(applicationIndex) * lowerImages.size() + lowerIndex;
        auto& slot = (compute ? computeCopies : copies).at(pair);
        if (!slot) {
            const VkImage source = images.at(applicationIndex);
            const VkImage target = lowerImages.at(lowerIndex);
            try {
                slot.emplace(vk, compute ? computeCopyPool : vk.cmdpool());
                slot->begin(vk, VK_COMMAND_BUFFER_USAGE_SIMULTANEOUS_USE_BIT);
                // The app's present layout maps to GENERAL on its private image.
                // The lower image is discarded because the whole extent is written.
                const std::array preBarriers{
                    barrier(source, VK_ACCESS_MEMORY_WRITE_BIT, VK_ACCESS_TRANSFER_READ_BIT,
                        present_layout::backingLayout, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL),
                    barrier(target, VK_ACCESS_NONE, VK_ACCESS_TRANSFER_WRITE_BIT,
                        VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, compute ? queue->realCopyFamily : copyFamily),
                };
                const std::array postBarriers{
                    barrier(source, VK_ACCESS_TRANSFER_READ_BIT, VK_ACCESS_MEMORY_READ_BIT,
                        VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, present_layout::backingLayout),
                    barrier(target, VK_ACCESS_TRANSFER_WRITE_BIT, VK_ACCESS_MEMORY_READ_BIT,
                        VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, VK_IMAGE_LAYOUT_PRESENT_SRC_KHR, compute ? queue->realCopyFamily : copyFamily),
                };
                const auto first = static_cast<uint32_t>(pair * 2);
                if (copyTimes) {
                    // The submit's waits block the transfer stage, so the start stamp follows them.
                    copyTimes->reset(slot->handle(), first, 2);
                    copyTimes->write(slot->handle(), VK_PIPELINE_STAGE_TRANSFER_BIT, first);
                }
                if (computeOutput) {
                    auto acquireBarriers = preBarriers;
                    acquireBarriers.front().srcAccessMask = VK_ACCESS_NONE;
                    auto releaseBarriers = postBarriers;
                    for (auto& releaseBarrier : releaseBarriers)
                        releaseBarrier.dstAccessMask = VK_ACCESS_NONE;
                    const auto cmd = slot->handle();
                    // Both image transitions must wait at the same stage as the submit's semaphores.
                    funcs.CmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_TRANSFER_BIT,
                        0, 0, nullptr, 0, nullptr, static_cast<uint32_t>(acquireBarriers.size()),
                        acquireBarriers.data());
                    constexpr VkImageSubresourceLayers subresource{
                        .aspectMask = VK_IMAGE_ASPECT_COLOR_BIT, .layerCount = 1,
                    };
                    const VkImageCopy region{
                        .srcSubresource = subresource, .dstSubresource = subresource,
                        .extent = {extent.width, extent.height, 1},
                    };
                    if (compute) {
                        viaBuffer(cmd, source, target);
                    } else {
                        funcs.CmdCopyImage(cmd, source, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL,
                            target, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, 1, &region);
                    }
                    funcs.CmdPipelineBarrier(cmd, VK_PIPELINE_STAGE_TRANSFER_BIT, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
                        0, 0, nullptr, 0, nullptr, static_cast<uint32_t>(releaseBarriers.size()),
                        releaseBarriers.data());
                } else {
                    slot->blitImage(vk, preBarriers, {source, target}, extent, postBarriers);
                }
                if (copyTimes) {
                    copyTimes->write(slot->handle(), VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, first + 1);
                    copyTimed.at(pair) = 1;
                }
                slot->end(vk);
            } catch (...) {
                slot.reset();
                throw;
            }
        }
        return slot->handle();
    }

    VkCommandPool InternalSwapchainImages::generatedPool() const noexcept { return impl->genPool; }

    void InternalSwapchainImages::recordGeneratedTransfer(VkCommandBuffer cmd, VkImage source, VkImage target) const {
        constexpr auto stage = VK_PIPELINE_STAGE_TRANSFER_BIT;
        const std::array before{
            barrier(source, 0, VK_ACCESS_TRANSFER_READ_BIT, VK_IMAGE_LAYOUT_GENERAL, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL),
            barrier(target, 0, VK_ACCESS_TRANSFER_WRITE_BIT, VK_IMAGE_LAYOUT_UNDEFINED, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, impl->queue->realCopyFamily),
        };
        impl->funcs.CmdPipelineBarrier(cmd, stage, stage, 0, 0, nullptr, 0, nullptr, 2, before.data());
        impl->viaBuffer(cmd, source, target);
        const std::array after{
            barrier(source, VK_ACCESS_TRANSFER_READ_BIT, 0, VK_IMAGE_LAYOUT_TRANSFER_SRC_OPTIMAL, VK_IMAGE_LAYOUT_GENERAL),
            barrier(target, VK_ACCESS_TRANSFER_WRITE_BIT, 0, VK_IMAGE_LAYOUT_TRANSFER_DST_OPTIMAL, VK_IMAGE_LAYOUT_PRESENT_SRC_KHR, impl->queue->realCopyFamily),
        };
        impl->funcs.CmdPipelineBarrier(cmd, stage, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 0, 0, nullptr, 0, nullptr, 2, after.data());
    }

    VkResult InternalSwapchainImages::ensureCopies(const vk::Vulkan& vk,
            const uint32_t applicationIndex) {
        try {
            for (uint32_t lowerIndex = 0; lowerIndex < impl->lowerImages.size(); ++lowerIndex) {
                static_cast<void>(impl->copyCommandFor(vk, applicationIndex, lowerIndex));
                if (impl->computeCopyPool)
                    static_cast<void>(impl->copyCommandFor(vk, applicationIndex, lowerIndex, true));
            }
            return VK_SUCCESS;
        } catch (const ls::vulkan_error& error) {
            return error.error();
        } catch (const std::exception&) {
            return VK_ERROR_UNKNOWN;
        }
    }

    VkResult InternalSwapchainImages::submitCopyLocked(const VkQueue queue,
            const uint32_t applicationIndex, const uint32_t lowerIndex, const uint32_t slot,
            const std::span<const VkSemaphore> waits) {
        VkResult result = VK_ERROR_UNKNOWN;
        // The copy signals the release timeline of its submit queue.
        const bool compute = impl->computeCopyPool && queue == impl->queue->queue;
        const ReleaseSignal signal = compute
            ? ReleaseSignal{ReleaseTimeline::Compute, impl->lastComputeReleaseValue + 1}
            : impl->releaseSignalOn(queue);
        try {
            const auto& recorded = (compute ? impl->computeCopies : impl->copies).at(
                static_cast<size_t>(applicationIndex) * impl->lowerImages.size() + lowerIndex);
            if (recorded) {
                const VkCommandBuffer command = recorded->handle();
                std::vector<VkSemaphore> allWaits(waits.begin(), waits.end());
                allWaits.push_back(impl->lowerAcquire.at(slot).handle());
                const std::vector<uint64_t> waitValues(allWaits.size(), 0);
                // The graphics blit begins with a TOP_OF_PIPE layout transition.
                // Order it after both the acquire and the source writer too.
                const std::vector<VkPipelineStageFlags> stages(allWaits.size(), VK_PIPELINE_STAGE_ALL_COMMANDS_BIT);
                const std::array<VkSemaphore, 2> signals{
                    impl->copied.at(lowerIndex).handle(), impl->timelineHandle(signal.timeline),
                };
                const std::array<uint64_t, 2> signalValues{0, signal.value};
                const VkTimelineSemaphoreSubmitInfo timeline{
                    .sType = VK_STRUCTURE_TYPE_TIMELINE_SEMAPHORE_SUBMIT_INFO,
                    .waitSemaphoreValueCount = static_cast<uint32_t>(waitValues.size()),
                    .pWaitSemaphoreValues = waitValues.data(),
                    .signalSemaphoreValueCount = static_cast<uint32_t>(signalValues.size()),
                    .pSignalSemaphoreValues = signalValues.data(),
                };
                const VkSubmitInfo submit{
                    .sType = VK_STRUCTURE_TYPE_SUBMIT_INFO,
                    .pNext = &timeline,
                    .waitSemaphoreCount = static_cast<uint32_t>(allWaits.size()),
                    .pWaitSemaphores = allWaits.data(),
                    .pWaitDstStageMask = stages.data(),
                    .commandBufferCount = 1,
                    .pCommandBuffers = &command,
                    .signalSemaphoreCount = static_cast<uint32_t>(signals.size()),
                    .pSignalSemaphores = signals.data(),
                };
                const size_t pair = static_cast<size_t>(applicationIndex) * impl->lowerImages.size() + lowerIndex;
                if (impl->copyTimes) {
                    const std::lock_guard leafLock(impl->leaf);
                    collectCopyTimestampsLocked(pair);
                }
                if (compute) {
                    result = impl->funcs.QueueSubmit(impl->queue->realCopyQueue, 1, &submit,
                        impl->lowerFences.at(slot));
                } else {
                    result = queue == impl->queue->queue
                        ? submitPrivate(*impl->queue, impl->funcs.QueueSubmit, submit, impl->lowerFences.at(slot),
                            SubmitTag{.kind = submitKindCopy, .applicationIndex = applicationIndex, .lowerIndex = lowerIndex})
                        : impl->funcs.QueueSubmit(queue, 1, &submit, impl->lowerFences.at(slot));
                }
                if (result == VK_SUCCESS) {
                    {
                        const std::lock_guard leafLock(impl->leaf);
                        if (impl->copyTimes && impl->copyTimed.at(pair)) {
                            impl->copyPending.at(pair) = 1;
                            impl->copyPendingValue.at(pair) = signal.value;
                            impl->copyPendingSource.at(pair) = applicationIndex < impl->images.size()
                                ? impl->copySource[applicationIndex].load(std::memory_order_relaxed) : 0;
                            impl->copyPendingTimeline.at(pair) = signal.timeline;
                        }
                        impl->lastValueOf(signal.timeline) = signal.value;
                    }
                    static_cast<void>(impl->ring.complete(applicationIndex, signal.value, signal.timeline));
                    return VK_SUCCESS;
                }
            }
        } catch (const std::exception&) {
            result = VK_ERROR_UNKNOWN;
        }
        // Nothing was submitted. Free the image at the last value of this copy's timeline, and keep the failure.
        impl->failSticky(result);
        {
            const std::lock_guard leafLock(impl->leaf);
            static_cast<void>(impl->ring.complete(applicationIndex, impl->lastValueOf(signal.timeline), signal.timeline));
        }
        return result;
    }

    void InternalSwapchainImages::enableCopyTimestamps(const vk::Vulkan& vk,
            const PFN_vkGetCalibratedTimestampsKHR calibrate, const uint64_t context) noexcept {
        if (impl->copyTimesTried)
            return;
        impl->copyTimesTried = true;
        try {
            const size_t pairs = impl->copies.size();
            auto pool = std::make_unique<vk::TimestampQueryPool>(vk, static_cast<uint32_t>(pairs * 2));
            auto sources = std::make_unique<std::atomic<uint64_t>[]>(impl->images.size());
            const std::lock_guard lock(impl->queue->mutex);
            const std::lock_guard leafLock(impl->leaf);
            impl->copyClock.emplace(impl->device, calibrate, pool->timestampValidBits(),
                pool->timestampPeriodNanoseconds());
            impl->copyContext = context;
            impl->copyTimed.assign(pairs, 0);
            impl->copyPending.assign(pairs, 0);
            impl->copyPendingTimeline.assign(pairs, ReleaseTimeline::Private);
            impl->copyPendingValue.assign(pairs, 0);
            impl->copyPendingSource.assign(pairs, 0);
            impl->copySource = std::move(sources);
            impl->copyTimes = std::move(pool);
        } catch (const std::exception& error) {
            present_diagnostics::reportPacingGpuSplitUnavailable("real-copy-queries", error.what());
        } catch (...) {
            present_diagnostics::reportPacingGpuSplitUnavailable("real-copy-queries", "unknown error");
        }
    }

    void InternalSwapchainImages::noteCopySource(const uint32_t applicationIndex, const uint64_t source) noexcept {
        if (impl->copySource && applicationIndex < impl->images.size())
            impl->copySource[applicationIndex].store(source, std::memory_order_relaxed);
    }

    void InternalSwapchainImages::collectCopyTimestampsLocked(const size_t resubmitted) noexcept {
        if (!impl->copyTimes || !impl->copyClock)
            return;
        const auto now = present_diagnostics::Clock::now();
        if (!impl->copyClock->calibrated() || now - impl->copyClockAt >= std::chrono::seconds(1)) {
            impl->copyClockAt = now;
            static_cast<void>(impl->copyClock->recalibrate());
        }
        for (size_t pair = 0; pair < impl->copyPending.size(); ++pair) {
            if (!impl->copyPending[pair])
                continue;
            // FI2b rule 6: a pair's queries keep the timestamps of its previous run until this copy runs
            // (the copy's reset runs inside it), and those read back as available. Reading them early gave
            // game-queue records 100+ ms before their call. So a pending copy is read only once its timeline
            // has reached its value. A zero-timeout wait only polls, and VK_SUCCESS means the value was reached.
            const VkSemaphore timelineSemaphore = impl->timelineHandle(impl->copyPendingTimeline[pair]);
            const VkSemaphoreWaitInfo ranInfo{
                .sType = VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO,
                .semaphoreCount = 1,
                .pSemaphores = &timelineSemaphore,
                .pValues = &impl->copyPendingValue[pair],
            };
            const bool ran = impl->funcs.WaitSemaphoresKHR != nullptr &&
                impl->funcs.WaitSemaphoresKHR(impl->device, &ranInfo, 0) == VK_SUCCESS;
            bool available = false;
            int64_t startNs{}, endNs{};
            if (!ran) {
                if (pair != resubmitted)
                    continue; // still queued; read on a later submit
            } else {
                try {
                    if (const auto ticks = impl->copyTimes->tryTimestampsAt(static_cast<uint32_t>(pair * 2), 2);
                            ticks && impl->copyClock->calibrated()) {
                        startNs = impl->copyClock->monotonicNanoseconds(ticks->at(0));
                        endNs = impl->copyClock->monotonicNanoseconds(ticks->at(1));
                        available = startNs != 0 && endNs != 0;
                    } else if (!ticks && pair != resubmitted) {
                        continue; // still running; read on a later submit
                    }
                } catch (const std::exception&) {
                }
            }
            impl->copyPending[pair] = 0;
            present_diagnostics::logPacingRealCopyGpu(impl->copyContext, impl->copyPendingSource[pair],
                available, startNs, endNs, impl->copyPendingTimeline[pair] == ReleaseTimeline::Call,
                impl->copyPendingTimeline[pair] == ReleaseTimeline::Compute);
        }
    }
}

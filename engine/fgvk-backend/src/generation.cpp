/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "context_impl.hpp"
#include "helpers/timestamp_upload_cache.hpp"
#include <iostream>
#include <exception>
#include <stdexcept>
#include <string_view>

using namespace fgvk;
using namespace fgvk::backend;

namespace {
    double profileMicroseconds(const ProfileClock::time_point start) {
        return std::chrono::duration<double, std::micro>(ProfileClock::now() - start).count();
    }

    /// Writes one timestamp per recorded step into a phase's pool. Default-constructed marks write nothing,
    /// so the unprofiled recording is unchanged.
    class PassStepMarks {
    public:
        PassStepMarks() = default;
        PassStepMarks(const vk::TimestampQueryPool& queries, VkCommandBuffer cmd,
                uint32_t first, std::vector<std::string>& nameList)
            : pool(&queries), commandBuffer(cmd), next(first), names(&nameList) {}

        explicit operator bool() const { return this->pool != nullptr; }

        /// Batch start: query zero, before the first step.
        void start() const {
            if (this->pool)
                this->pool->write(this->commandBuffer, VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, 0);
        }
        /// Ends a step after the commands recorded since the previous mark.
        void mark(std::string_view name) {
            if (!this->pool)
                return;
            if (this->next >= PassStepProfilingState::queryCount)
                throw std::logic_error("GP1 pass-step timestamps exceed the query pool");
            this->pool->write(this->commandBuffer, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, this->next++);
            this->names->emplace_back(name);
        }
    private:
        const vk::TimestampQueryPool* pool{};
        VkCommandBuffer commandBuffer{};
        uint32_t next{};
        std::vector<std::string>* names{};
    };

    constexpr std::array<std::string_view, 3> alpha0Steps{"alpha0.s0", "alpha0.s1", "alpha0.s2"};
    constexpr std::array<std::string_view, 4> beta1Steps{"beta1.0", "beta1.1", "beta1.2", "beta1.3"};
    constexpr std::array<std::string_view, 7> gamma0Steps{
        "gamma0.0", "gamma0.1", "gamma0.2", "gamma0.3", "gamma0.4", "gamma0.5", "gamma0.6"};
    constexpr std::array<std::string_view, 7> gamma1Steps{
        "gamma1.0", "gamma1.1", "gamma1.2", "gamma1.3", "gamma1.4", "gamma1.5", "gamma1.6"};
    constexpr std::array<std::string_view, 3> delta0Steps{"delta0.0", "delta0.1", "delta0.2"};
    constexpr std::array<std::string_view, 3> delta1Steps{"delta1.0", "delta1.1", "delta1.2"};

    /// wait on a batch fence with the time left in a budget shared by several waits
    /// @returns true if the fence signalled
    bool waitWithBudget(const vk::Fence& fence, const vk::Vulkan& vulkan, uint64_t& remainingNs) {
        const auto started = std::chrono::steady_clock::now();
        const bool signalled = fence.wait(vulkan, remainingNs);
        const auto spentNs = static_cast<uint64_t>(std::chrono::duration_cast<std::chrono::nanoseconds>(
            std::chrono::steady_clock::now() - started).count());
        remainingNs = spentNs >= remainingNs ? 0 : remainingNs - spentNs;
        return signalled;
    }
}

void Instance::scheduleFrames(Context& context) { // NOLINT (static)
#ifdef FGVK_TESTING_RENDERDOC
    const auto& impl = this->m_impl;
    if (impl->getRenderDocAPI()) {
        impl->getRenderDocAPI()->StartFrameCapture(
            RENDERDOC_DEVICEPOINTER_FROM_VKINSTANCE(impl->getVulkan().inst()),
            nullptr);
    }
#endif
    try {
        context.scheduleFrames();
    } catch (const std::exception& e) {
        context.markScheduleFailure();
        throw backend::error("Unable to schedule frames", e);
    }
#ifdef FGVK_TESTING_RENDERDOC
    if (impl->getRenderDocAPI()) {
        impl->getVulkan().df().DeviceWaitIdle(impl->getVulkan().dev());
        impl->getRenderDocAPI()->EndFrameCapture(
            RENDERDOC_DEVICEPOINTER_FROM_VKINSTANCE(impl->getVulkan().inst()),
            nullptr);
    }
#endif
}

void Instance::scheduleFrames(Context& context, std::span<const float> timestamps, size_t outputSet) { // NOLINT (static)
    if (timestamps.empty())
        throw backend::error("At least one interpolation timestamp is required");
#ifdef FGVK_TESTING_RENDERDOC
    const auto& impl = this->m_impl;
    if (impl->getRenderDocAPI()) {
        impl->getRenderDocAPI()->StartFrameCapture(
            RENDERDOC_DEVICEPOINTER_FROM_VKINSTANCE(impl->getVulkan().inst()),
            nullptr);
    }
#endif
    try {
        context.scheduleFrames(timestamps, outputSet);
    } catch (const std::exception& e) {
        context.markScheduleFailure();
        throw backend::error("Unable to schedule frames", e);
    }
#ifdef FGVK_TESTING_RENDERDOC
    if (impl->getRenderDocAPI()) {
        impl->getVulkan().df().DeviceWaitIdle(impl->getVulkan().dev());
        impl->getRenderDocAPI()->EndFrameCapture(
            RENDERDOC_DEVICEPOINTER_FROM_VKINSTANCE(impl->getVulkan().inst()),
            nullptr);
    }
#endif
}

void Instance::scheduleFrameHistory(Context& context) { // NOLINT (static)
    try {
        context.scheduleFrameHistory();
    } catch (const std::exception&) {
        context.markScheduleFailure();
        throw;
    }
}

void Instance::abandonSourceFrame(Context& context) { // NOLINT (static)
    context.abandonSourceFrame();
}

bool Instance::contextReady(const Context& context) const {
    return context.waitForIdle(0);
}

void Context::prepareWork(const bool drainAll) {
    // A new scheduling attempt starts with no batch submitted.
    this->batchSubmitted = false;
    if (this->broken)
        throw backend::error("inline frame-generation context is broken; close it and open another");
    if (!this->imagesInitialized)
        this->initializeImages();
    const auto start = this->profiling ? ProfileClock::now() : ProfileClock::time_point{};
    // Profiling drains every batch so that its readback sees completed queries.
    const bool waitAll = drainAll || this->profiling != nullptr;
    const size_t current = this->fidx % inFlightDepth;
    std::array<bool, inFlightDepth> signalled{};
    if (!waitScheduledFences(this->fenceScheduled, inFlightDepth, current, waitAll,
            previousWorkFenceTimeoutNs,
            [this](const size_t slot, uint64_t& remainingNs) {
                return waitWithBudget(this->cmdbufFences.at(slot), this->ctx.vk, remainingNs);
            },
            signalled)) {
        std::cerr << "framegen-vulkan: backend work fence timed out after "
                  << previousWorkFenceTimeout.count() << " ms; "
                     "aborting frame scheduling\n";
        throw backend::error("Timeout waiting for previous frame to complete");
    }
    if (this->split)
        this->collectSplitProfiles(signalled);
    if (this->profiling) {
        const double previousWaitUs = profileMicroseconds(start);
        // The fence waits above prove completion before queries are reused.
        // Diagnostic readback must never change scheduling/recovery. It still
        // reads the scheduled flags, so they are cleared only after it runs.
        try {
            this->profiling->completed.collectAfterCompletion(this->fidx,
                this->hasScheduledWork() && this->profiling->generatedCount > 0, [&] {
                const auto readStarted = ProfileClock::now();
                auto completed = this->readFrameProfile();
                completed.cpuReadbackUs = profileMicroseconds(readStarted);
                return completed;
            });
        } catch (const std::exception& error) {
            std::cerr << "framegen-vulkan: GPU pacing profile unavailable; reason=query-readback; "
                      << error.what() << '\n';
        }
        this->profiling->timings.cpuPreviousWaitUs = previousWaitUs;
        this->profiling->timings.cpuGenerationSubmitUs = 0.0;
    }
    for (size_t slot = 0; slot < inFlightDepth; ++slot) {
        if (signalled.at(slot))
            this->fenceScheduled.at(slot) = false;
    }
}

const vk::CommandBuffer& Context::recordPrepass(bool generated) {
    auto& commands = this->opticalFlow && !generated ? this->opticalHistory : this->cmdbufs.at(0);
    auto& recorded = commands.at(this->fidx % commandPhaseCount);
    if (!recorded) {
        vk::CommandBuffer cmdbuf = this->newCommandBuffer();
        cmdbuf.begin(ctx.vk, 0);

        // A pipeline barrier's first scope includes every earlier submission on
        // this queue, so this batch's prepass starts only after all previous
        // batches' work. This replaces the CPU wait that used to serialize the
        // single-instance pyramid and history images.
        const VkMemoryBarrier batchOrder{
            .sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER,
            .srcAccessMask = VK_ACCESS_MEMORY_WRITE_BIT,
            .dstAccessMask = VK_ACCESS_MEMORY_READ_BIT | VK_ACCESS_MEMORY_WRITE_BIT,
        };
        ctx.vk.get().df().CmdPipelineBarrier(cmdbuf.handle(),
            VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
            0, 1, &batchOrder, 0, nullptr, 0, nullptr);

        if (this->split) {
            // Reset this phase's pool before its first split boundary of the batch.
            const auto& pool = this->split->pools.at(this->fidx % commandPhaseCount).value();
            pool.reset(cmdbuf.handle());
            pool.write(cmdbuf.handle(), VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, 0);
        }
        if (this->profiling) {
            this->profiling->queries.reset(cmdbuf.handle());
            this->profiling->queries.write(cmdbuf.handle(), VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, 0);
        }
        // GP1: reset this phase's step pool before its first write, then mark the batch start.
        PassStepMarks marks;
        if (this->passSteps && (!this->opticalFlow || generated)) {
            const auto phase = this->fidx % commandPhaseCount;
            auto& names = this->passSteps->names.at(phase);
            names.prepass.clear();
            const auto& pool = *this->passSteps->pools.at(phase);
            pool.reset(cmdbuf.handle());
            marks = PassStepMarks(pool, cmdbuf.handle(), 1, names.prepass);
            marks.start();
        }

        // Attached optical flow relies on the source timeline for visibility.
        // Its history-only step may run before the other slot has a layout.
        if (!this->attached || !this->opticalFlow) {
            const auto shared = this->sharedOwnership();
            const std::array sourceAcquires{
                vk::externalImageAcquire(this->sourceImages.first.handle(), shared.family, VK_ACCESS_SHADER_READ_BIT, shared.foreign),
                vk::externalImageAcquire(this->sourceImages.second.handle(), shared.family, VK_ACCESS_SHADER_READ_BIT, shared.foreign),
            };
            ctx.vk.get().df().CmdPipelineBarrier(cmdbuf.handle(),
                VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                0, 0, nullptr, 0, nullptr, static_cast<uint32_t>(sourceAcquires.size()), sourceAcquires.data());
        }

        // Colour conversion is per source slot. Every batch, history-only or generated, converts only its newest
        // slot, fidx % 2 (the layer's source index; see OpticalFlow::luma). The converted working images persist
        // per slot, so the other slot keeps the conversion of its own batch. Lossless converts the same slot.
        if (this->sourceColorConversion)
            this->sourceColorConversion->render(ctx.vk, cmdbuf, this->fidx);
        if (this->profiling)
            this->profiling->queries.write(cmdbuf.handle(), VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 1);
        if (this->opticalFlow) {
            // Luma of the newest slot is computed here, in the batch where its frame arrives; the history-only
            // step stops after it, so the attached history never touches the other slot's layout.
            const auto mark = [&marks](const std::string_view name) { marks.mark(name); };
            this->opticalFlow->luma(ctx, cmdbuf, this->fidx, mark);
            if (generated) {
                // Optical flow fits motion from both slots and prepares the previous pair's HUD map.
                this->opticalFlow->fit(ctx, cmdbuf, this->fidx, mark);
            }
        } else {
            this->lossless->mipmaps.render(ctx.vk, cmdbuf, this->fidx);
            marks.mark("mipmaps");
            // Pyramid levels share no writable images. Record one dependency per
            // stage, allowing the seven levels to fill the GPU together.
            std::vector<ManagedDispatch> batch;
            batch.reserve(this->lossless->alpha0.size());
            for (size_t stage = 0; stage < 3; ++stage) {
                batch.clear();
                for (size_t i = 0; i < 7; ++i)
                    batch.push_back(this->lossless->alpha0.at(6 - i).getDispatch(stage));
                ManagedShader::dispatchIndependent(ctx.vk, cmdbuf, batch);
                marks.mark(alpha0Steps.at(stage));
            }
            batch.clear();
            for (size_t i = 0; i < 7; ++i)
                batch.push_back(this->lossless->alpha1.at(6 - i).getDispatch(this->fidx));
            ManagedShader::dispatchIndependent(ctx.vk, cmdbuf, batch);
            marks.mark("alpha1");
            this->lossless->beta0.render(ctx.vk, cmdbuf, this->fidx);
            marks.mark("beta0");
            if (!marks) {
                this->lossless->beta1.render(ctx.vk, cmdbuf);
            } else {
                const auto steps = this->lossless->beta1.dispatches();
                for (size_t set = 0; set < steps.size(); ++set) {
                    steps.at(set).shader.get().dispatch(ctx.vk, cmdbuf, steps.at(set).extent);
                    marks.mark(beta1Steps.at(set));
                }
            }
        }

        if (this->profiling)
            this->profiling->queries.write(cmdbuf.handle(), VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 2);
        if (this->split)
            this->split->pools.at(this->fidx % commandPhaseCount).value().write(
                cmdbuf.handle(), VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 1);

        cmdbuf.end(ctx.vk);
        recorded.emplace(std::move(cmdbuf));
    }
    return *recorded;
}

const vk::CommandBuffer& Context::recordSourceRelease() {
    auto& recorded = this->sourceRelease.at(this->fidx % commandPhaseCount);
    if (!recorded) {
        vk::CommandBuffer command = this->newCommandBuffer();
        command.begin(ctx.vk, 0);
        // This command follows the last generated output in the same submission, so a
        // bottom-of-pipe boundary here marks that output's completion for any output count.
        if (this->split)
            this->split->pools.at(this->fidx % commandPhaseCount).value().write(
                command.handle(), VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 2);
        // Attached optical flow relies on the source timeline for visibility.
        // Its history-only step may run before the other slot has a layout.
        if (!this->attached || !this->opticalFlow) {
            const auto shared = this->sharedOwnership();
            const std::array releases{
                vk::externalImageRelease(this->sourceImages.first.handle(), shared.family, VK_ACCESS_SHADER_READ_BIT,
                    VK_IMAGE_LAYOUT_GENERAL, shared.foreign),
                vk::externalImageRelease(this->sourceImages.second.handle(), shared.family, VK_ACCESS_SHADER_READ_BIT,
                    VK_IMAGE_LAYOUT_GENERAL, shared.foreign),
            };
            ctx.vk.get().df().CmdPipelineBarrier(command.handle(),
                VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT, VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT,
                0, 0, nullptr, 0, nullptr, static_cast<uint32_t>(releases.size()), releases.data());
        }

        // Include the final ownership handoff in the profiled batch span.
        if (this->profiling)
            this->profiling->queries.write(command.handle(), VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 3);
        if (this->split)
            this->split->pools.at(this->fidx % commandPhaseCount).value().write(
                command.handle(), VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, 3);
        command.end(ctx.vk);
        recorded.emplace(std::move(command));
    }
    return *recorded;
}

void Context::schedulePrepass(const VkFence completionFence, const bool generated) {
    const auto& cmdbuf = this->recordPrepass(generated);
    const std::array commands{cmdbuf.handle(), this->recordSourceRelease().handle()};
    // Preserve the completed fence while allocation/recording can still fail.
    // From the first submit onward, retain the context even if a later submit
    // fails before the final fence can be signalled.
    this->cmdbufFences.at(this->fidx % inFlightDepth).reset(this->ctx.vk);
    const auto start = this->profiling ? ProfileClock::now() : ProfileClock::time_point{};
    // History-only work must release the shared timeline too, so another
    // application queue can safely start the next attached batch.
    const bool releaseAttachedHistory = this->attached && !generated;
    vk::CommandBuffer::submitCommands(this->ctx.vk,
        std::span{commands}.first(completionFence != VK_NULL_HANDLE ? 2 : 1),
        {}, this->syncSemaphore.handle(), this->idx,
        {}, releaseAttachedHistory ? this->syncSemaphore.handle() : this->prepassSemaphore.handle(),
        this->idx + (releaseAttachedHistory ? 1 : 0),
        completionFence
    );
    this->fenceScheduled.at(this->fidx % inFlightDepth) = true;
    this->batchSubmitted = true;
    if (this->profiling)
        this->profiling->timings.cpuPrepassSubmitUs = profileMicroseconds(start);

    this->idx += releaseAttachedHistory ? 2 : 1;
}

void Context::scheduleFrames() {
    this->scheduleFrames({}, 0);
}

void Context::scheduleFrames(std::span<const float> timestamps, size_t outputSet) {
    if (outputSet >= this->outputSets)
        throw backend::error("Output set is out of range");
    const size_t outputOffset = outputSet * this->capacity;
    const bool explicitTimestamps = !timestamps.empty();
    const size_t generatedFrameCount = explicitTimestamps
        ? timestamps.size()
        : this->capacity;
    if (generatedFrameCount > this->capacity)
        throw backend::error("Too many interpolation timestamps for this context");
    if (generatedFrameCount == 0) {
        this->scheduleFrameHistory();
        return;
    }

    float previousTimestamp = 0.0F;
    if (explicitTimestamps) {
        for (const float timestamp : timestamps) {
            if (timestamp <= previousTimestamp || timestamp >= 1.0F)
                throw backend::error(
                    "Interpolation timestamps must be strictly increasing between 0 and 1"
                );
            previousTimestamp = timestamp;
        }
    }

    // A changed timestamp rewrites a constant buffer that in-flight batches may
    // still read, so drain them all first. Unchanged timestamps write nothing.
    bool drainAll = false;
    if (explicitTimestamps) {
        for (size_t i = 0; i < timestamps.size(); ++i)
            drainAll = drainAll || timestamps[i] != this->constantBufferTimestamps.at(i);
    }
    this->prepareWork(drainAll);
    this->recordSplitBatch(true);
    if (this->profiling)
        this->profiling->generatedCount = generatedFrameCount;

    // Every generated pass has its own uniform buffer. prepareWork drained all
    // in-flight batches before any changed timestamp, so this upload cannot
    // race with a batch that still reads the old value.
    if (explicitTimestamps) {
        for (size_t i = 0; i < timestamps.size(); ++i) {
            // The midpoint uses the original specialized pipeline. On live multiplier changes,
            // invalidate its cached binding in all output sets after prepareWork has drained them.
            if (this->opticalFlow && this->opticalFlow->usesSleet() &&
                    (timestamps[i] == 0.5F) != (this->constantBufferTimestamps.at(i) == 0.5F)) {
                for (size_t slot = 1 + i; slot < this->cmdbufs.size(); slot += this->capacity)
                    for (auto& command : this->cmdbufs.at(slot))
                        command.reset();
            }
            backend::uploadChangedTimestamp(
                this->constantBufferTimestamps, i, timestamps[i],
                [this, i](const float timestamp) {
                    auto constants = backend::getDefaultConstantBuffer(
                        0, 1, this->ctx.hdr, this->ctx.flow
                    );
                    constants.timestamp = timestamp;
                    this->ctx.constantBuffers.at(i).write(
                        this->ctx.vk, constants
                    );
                }
            );
        }
    }

    // Finish fallible allocation/recording before submitting any work. A cold
    // cache failure must not leave a prepass without its completion fence.
    const auto& sourceReleaseCommand = this->recordSourceRelease();
    // GP1 names the generated steps after this phase's prepass, so record the prepass first.
    if (this->passSteps)
        static_cast<void>(this->recordPrepass(true));
    for (size_t i = 0; i < generatedFrameCount; i++) {
        auto& recorded = this->cmdbufs.at(1 + outputOffset + i).at(this->fidx % commandPhaseCount);
        if (!recorded) {
            vk::CommandBuffer cmdbuf = this->newCommandBuffer();
            cmdbuf.begin(ctx.vk, 0);

            if (this->profiling)
                this->profiling->queries.write(cmdbuf.handle(), VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, static_cast<uint32_t>(4 + i * 3));

            // Every generated output is fully overwritten. Discarding its old
            // contents permits taking ownership without a consumer release.
            const VkImageMemoryBarrier discard{
                .sType = VK_STRUCTURE_TYPE_IMAGE_MEMORY_BARRIER,
                .dstAccessMask = VK_ACCESS_SHADER_WRITE_BIT,
                .oldLayout = VK_IMAGE_LAYOUT_UNDEFINED,
                .newLayout = VK_IMAGE_LAYOUT_GENERAL,
                .srcQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .dstQueueFamilyIndex = VK_QUEUE_FAMILY_IGNORED,
                .image = this->destImages.at(outputOffset + i).handle(),
                .subresourceRange = {VK_IMAGE_ASPECT_COLOR_BIT, 0, 1, 0, 1},
            };
            ctx.vk.get().df().CmdPipelineBarrier(cmdbuf.handle(),
                VK_PIPELINE_STAGE_TOP_OF_PIPE_BIT, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                0, 0, nullptr, 0, nullptr, 1, &discard);

            // GP1 times the first output only; later outputs record unmarked.
            PassStepMarks marks;
            if (this->passSteps && i == 0) {
                const auto phase = this->fidx % commandPhaseCount;
                auto& names = this->passSteps->names.at(phase);
                names.generated.clear();
                const auto& pool = *this->passSteps->pools.at(phase);
                marks = PassStepMarks(pool, cmdbuf.handle(), 1 + static_cast<uint32_t>(names.prepass.size()),
                    names.generated);
            }
            if (this->opticalFlow) {
                this->opticalFlow->synthesize(ctx, cmdbuf, this->fidx,
                    this->workingDestImages ? i : outputOffset + i, this->constantBufferTimestamps.at(i),
                    [&marks](std::string_view name) { marks.mark(name); });
            } else {
                const auto& pass = this->passes.at(i);
                for (size_t j = 0; j < 7; j++) {
                    pass.gamma0.at(j).render(ctx.vk, cmdbuf, this->fidx);
                    marks.mark(gamma0Steps.at(j));
                    pass.gamma1.at(j).render(ctx.vk, cmdbuf);
                    marks.mark(gamma1Steps.at(j));

                    if (j < 4) continue;
                    pass.delta0.at(j - 4).render(ctx.vk, cmdbuf, this->fidx);
                    marks.mark(delta0Steps.at(j - 4));
                    pass.delta1.at(j - 4).render(ctx.vk, cmdbuf);
                    marks.mark(delta1Steps.at(j - 4));
                }
                pass.generate.at(this->workingDestImages ? 0 : outputSet).render(ctx.vk, cmdbuf, this->fidx);
                marks.mark("generate");
            }
            if (this->profiling)
                this->profiling->queries.write(cmdbuf.handle(), VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, static_cast<uint32_t>(5 + i * 3));
            if (this->destColorConversion)
                this->destColorConversion->render(ctx.vk, cmdbuf, outputOffset + i);

            vk::releaseExternalImage(ctx.vk, cmdbuf.handle(), this->destImages.at(outputOffset + i).handle(),
                VK_ACCESS_SHADER_WRITE_BIT, VK_PIPELINE_STAGE_COMPUTE_SHADER_BIT,
                VK_IMAGE_LAYOUT_GENERAL, this->sharedOwnership());

            if (this->profiling)
                this->profiling->queries.write(cmdbuf.handle(), VK_PIPELINE_STAGE_BOTTOM_OF_PIPE_BIT, static_cast<uint32_t>(6 + i * 3));

            cmdbuf.end(ctx.vk);
            recorded.emplace(std::move(cmdbuf));
        }
    }

    if (generatedFrameCount == 1) {
        const auto& prepass = this->recordPrepass(true);
        auto& recordedDependency = this->prepassDependency.at(this->fidx % commandPhaseCount);
        if (!recordedDependency) {
            // Keep this dependency separate from the phase recordings so the
            // multiple-output path retains its existing barriers.
            vk::CommandBuffer dependency = this->newCommandBuffer();
            dependency.begin(ctx.vk, 0);
            const VkMemoryBarrier barrier{
                .sType = VK_STRUCTURE_TYPE_MEMORY_BARRIER,
                .srcAccessMask = VK_ACCESS_MEMORY_WRITE_BIT,
                .dstAccessMask = VK_ACCESS_MEMORY_READ_BIT | VK_ACCESS_MEMORY_WRITE_BIT,
            };
            ctx.vk.get().df().CmdPipelineBarrier(dependency.handle(),
                VK_PIPELINE_STAGE_ALL_COMMANDS_BIT, VK_PIPELINE_STAGE_ALL_COMMANDS_BIT,
                0, 1, &barrier, 0, nullptr, 0, nullptr);
            dependency.end(ctx.vk);
            recordedDependency.emplace(std::move(dependency));
        }
        const std::array commands{
            prepass.handle(), recordedDependency->handle(),
            this->cmdbufs.at(1 + outputOffset).at(this->fidx % commandPhaseCount)->handle(),
            sourceReleaseCommand.handle(),
        };
        // Finish fallible recording before resetting the completion fence.
        this->cmdbufFences.at(this->fidx % inFlightDepth).reset(this->ctx.vk);
        const auto start = this->profiling ? ProfileClock::now() : ProfileClock::time_point{};
        vk::CommandBuffer::submitCommands(this->ctx.vk, commands,
            {}, this->syncSemaphore.handle(), this->idx,
            {}, this->syncSemaphore.handle(), this->idx + 1, this->currentFence());
        this->fenceScheduled.at(this->fidx % inFlightDepth) = true;
        this->batchSubmitted = true;
        if (this->profiling) {
            this->profiling->timings.cpuPrepassSubmitUs = 0.0;
            this->profiling->timings.cpuGenerationSubmitUs = profileMicroseconds(start);
        }
        this->idx += 2;
    } else {
        this->schedulePrepass(VK_NULL_HANDLE, true);
        const auto start = this->profiling ? ProfileClock::now() : ProfileClock::time_point{};
        for (size_t i = 0; i < generatedFrameCount; i++) {
            const auto& cmdbuf = *this->cmdbufs.at(1 + outputOffset + i).at(this->fidx % commandPhaseCount);
            const std::array commands{cmdbuf.handle(), sourceReleaseCommand.handle()};
            vk::CommandBuffer::submitCommands(this->ctx.vk,
                std::span{commands}.first(i == generatedFrameCount - 1 ? 2 : 1),
                {}, this->prepassSemaphore.handle(), this->idx - 1,
                {}, this->syncSemaphore.handle(), this->idx + i,
                i == generatedFrameCount - 1 ? this->currentFence() : VK_NULL_HANDLE);
            this->batchSubmitted = true;
        }
        if (this->profiling)
            this->profiling->timings.cpuGenerationSubmitUs = profileMicroseconds(start);
        this->idx += generatedFrameCount;
    }
    this->fidx++;
}

void Context::abandonSourceFrame() {
    if (!this->attached)
        throw backend::error("abandonSourceFrame needs an attached context");
    if (this->broken)
        throw backend::error("inline frame-generation context is broken; it cannot skip a frame");
    // The caller's copy consumed one timeline value and one source slot with no batch. Advance
    // both counters, so the next batch waits on the value the caller's next copy signals and
    // reads the source slot that copy wrote.
    ++this->idx;
    ++this->fidx;
}

void Context::markScheduleFailure() {
    if (this->attached && this->batchSubmitted)
        this->broken = true;
}

void Context::scheduleFrameHistory() {
    this->prepareWork(false);
    this->recordSplitBatch(false);
    if (this->profiling)
        this->profiling->generatedCount = 0;
    this->schedulePrepass(this->currentFence(), false);
    this->fidx++;
}

bool Context::waitForIdle(const uint64_t timeoutNs) const {
    // One budget covers every scheduled batch, so timeoutNs == 0 only polls.
    return pollScheduledFences(this->fenceScheduled, inFlightDepth, timeoutNs,
        [this](const size_t slot, uint64_t& remainingNs) {
            return waitWithBudget(this->cmdbufFences.at(slot), this->ctx.vk, remainingNs);
        });
}

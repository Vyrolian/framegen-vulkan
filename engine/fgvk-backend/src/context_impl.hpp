/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "fence_ring.hpp"
#include "helpers/temporal_phases.hpp"
#include "fgvk-backend/fgvk.hpp"
#include "extraction/shader_registry.hpp"
#include "helpers/managed_shader.hpp"
#include "helpers/utils.hpp"
#include "fgvk-common/helpers/pointers.hpp"
#include "fgvk-common/helpers/file_descriptors.hpp"
#include "fgvk-common/vulkan/buffer.hpp"
#include "fgvk-common/vulkan/command_buffer.hpp"
#include "fgvk-common/vulkan/fence.hpp"
#include "fgvk-common/vulkan/external_image.hpp"
#include "fgvk-common/vulkan/gpu_clock.hpp"
#include "fgvk-common/vulkan/image.hpp"
#include "fgvk-common/vulkan/timeline_semaphore.hpp"
#include "fgvk-common/vulkan/timestamp_query_pool.hpp"
#include "fgvk-common/vulkan/vulkan.hpp"
#include "shaderchains/alpha0.hpp"
#include "shaderchains/alpha1.hpp"
#include "shaderchains/beta0.hpp"
#include "shaderchains/beta1.hpp"
#include "shaderchains/color_conversion.hpp"
#include "shaderchains/delta0.hpp"
#include "shaderchains/delta1.hpp"
#include "shaderchains/gamma0.hpp"
#include "shaderchains/gamma1.hpp"
#include "shaderchains/generate.hpp"
#include "shaderchains/mipmaps.hpp"
#include "shaderchains/optical_flow.hpp"

#include <algorithm>
#include <array>
#include <chrono>
#include <cstddef>
#include <cstdint>
#include <deque>
#include <filesystem>
#include <functional>
#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <string>
#include <utility>
#include <vector>

#include <vulkan/vulkan_core.h>
#include "helpers/completed_frame_profile.hpp"

#ifdef FGVK_TESTING_RENDERDOC
#include <renderdoc_app.h>
#endif

namespace fgvk::backend {
    struct FrameProfilingState {
        FrameProfilingState(const vk::Vulkan& vk, const size_t outputs, const bool collectCompleted) :
            // Three prepass boundaries, batch completion, and three per output.
            // Round up for the pair-sized pool; readback excludes the spare slot.
            queries(vk, static_cast<uint32_t>(((4 + outputs * 3 + 1) / 2) * 2)),
            completed(collectCompleted) {}
        vk::TimestampQueryPool queries;
        FrameProfile timings;
        size_t generatedCount{};
        CompletedFrameProfile completed;
    };

    using ProfileClock = std::chrono::steady_clock;

    /// Non-draining split boundaries: four per command phase, read only after the batch fence signals.
    struct SplitProfilingState {
        // Each phase's prepass resets its pool, so reads must precede that phase's next batch.
        std::array<std::optional<vk::TimestampQueryPool>, commandPhaseCount> pools;
        vk::CalibratedClock clock;
        ProfileClock::time_point calibratedAt{};
        // Set after a read failure; recorded commands remain valid but are no longer sampled.
        bool failed{};
        // Keep every completed generated batch for the diagnostics log (see enableSplitProfile).
        bool retainCompleted{};
        std::deque<SplitFrameProfile> completed;
        // The newest completed batch, whatever its kind; the pacing predictor reads it.
        std::optional<CompletedBatchEnd> latest;
    };

    /// GP1 diagnostics: one BOTTOM_OF_PIPE timestamp after each serial step of a batch, read only after
    /// the batch fence signalled. Window statistics cover generated batches, so every step has a sample there.
    struct PassStepProfilingState {
        // The prepass has 10 steps and the first generated output at most 33, plus the batch start.
        static constexpr uint32_t queryCount = 64;
        std::array<std::optional<vk::TimestampQueryPool>, commandPhaseCount> pools;
        // Names recorded with each phase's commands. Query k ends step k - 1: the prepass steps come
        // first, then the generated steps of the first output.
        struct PhaseNames {
            std::vector<std::string> prepass;
            std::vector<std::string> generated;
        };
        std::array<PhaseNames, commandPhaseCount> names;
        // Set after a failed read; recorded commands remain valid but are no longer sampled.
        bool failed{};
        std::vector<std::string> stepNames;
        std::vector<std::vector<int64_t>> samples;
        size_t batches{};
        std::vector<PassStepSummary> completed;
    };

    /// instance class
    class InstanceImpl {
    public:
        /// create an instance
        /// (see fgvk documentation)
        InstanceImpl(vk::PhysicalDeviceSelector selectPhysicalDevice,
            const std::filesystem::path& shaderDllPath,
            bool allowLowPrecision, Algorithm algorithm);
        /// borrow the application's device (attached mode); it is never destroyed here
        InstanceImpl(const vk::Vulkan& device,
            const std::filesystem::path& shaderDllPath,
            bool allowLowPrecision, Algorithm algorithm);

        /// get the Vulkan instance: the owned one, or the borrowed application device
        /// @return the Vulkan instance
        [[nodiscard]] const vk::Vulkan& getVulkan() const {
            return this->borrowed ? *this->borrowed : *this->owned;
        }
        /// whether this instance borrows the application's device
        [[nodiscard]] bool attached() const { return this->borrowed != nullptr; }
        /// the attached instance's own command pool, on the application's queue family (VK_NULL_HANDLE when detached)
        [[nodiscard]] VkCommandPool commandPool() const {
            return this->borrowed ? *this->attachedPool : VK_NULL_HANDLE;
        }
        /// guards every allocation from and free into commandPool(): command pools are externally synchronized
        [[nodiscard]] std::mutex& commandPoolLock() const { return this->attachedPoolMutex; }
        /// get the shader registry
        /// @return the shader registry
        [[nodiscard]] const auto& getShaderRegistry() const { return this->shaders; }
        [[nodiscard]] const auto& opticalFlowShaders() const { return this->opticalShaders; }
#ifdef FGVK_TESTING_RENDERDOC
        /// get the RenderDoc API
        /// @return the RenderDoc API
        [[nodiscard]] const auto& getRenderDocAPI() const { return this->renderdoc; }
#endif
        // The attached command pool and its mutex stay with this instance.
        InstanceImpl(const InstanceImpl&) = delete;
        InstanceImpl& operator=(const InstanceImpl&) = delete;
        InstanceImpl(InstanceImpl&&) = delete;
        InstanceImpl& operator=(InstanceImpl&&) = delete;
        ~InstanceImpl();
    private:
        std::optional<vk::Vulkan> owned; // created here unless attached
        const vk::Vulkan* borrowed{};    // the application's device when attached
        ls::owned_ptr<VkCommandPool> attachedPool; // attached only: this instance's pool, never the layer's
        mutable std::mutex attachedPoolMutex;
        std::optional<ShaderRegistry> shaders;
        std::optional<OpticalFlowShaders> opticalShaders;

#ifdef FGVK_TESTING_RENDERDOC
        std::optional<RENDERDOC_API_1_6_0> renderdoc;
#endif
    };

    /// Where a context's exchanged images and timeline come from. A detached context imports the
    /// descriptors it is given, which it consumes on entry. An attached context borrows handles
    /// that already exist on the application's device, which the caller keeps alive.
    struct ContextExchange {
        bool attached{};
        ls::FileDescriptorScope* sourceFds{};
        ls::FileDescriptorScope* destFds{};
        ls::FileDescriptorScope* syncFd{};
        std::pair<VkImage, VkImage> sources{VK_NULL_HANDLE, VK_NULL_HANDLE};
        std::span<const VkImage> destinations{};
        VkSemaphore timeline{VK_NULL_HANDLE};
        uint32_t outputSets{1};
    };

    /// context class
    class ContextImpl {
    public:
        /// create a context
        /// (see fgvk documentation)
        ContextImpl(const InstanceImpl& instance,
            ls::FileDescriptorScope& sourceFds, ls::FileDescriptorScope& destFds,
            ls::FileDescriptorScope& syncFd, VkExtent2D extent, FrameEncoding encoding, float flow, bool perf,
            uint32_t outputSets);
        /// create a context from either exchange kind (see ContextExchange)
        ContextImpl(const InstanceImpl& instance, const ContextExchange& exchange,
            VkExtent2D extent, FrameEncoding encoding, float flow, bool perf);

        // Borrowed scratch and cached descriptors require stable context owners.
        ContextImpl(const ContextImpl&) = delete;
        ContextImpl& operator=(const ContextImpl&) = delete;
        ContextImpl(ContextImpl&&) = delete;
        ContextImpl& operator=(ContextImpl&&) = delete;

        /// schedule frames
        /// (see fgvk documentation)
        void scheduleFrames();

        void enableFrameProfiling(bool collectCompleted);
        [[nodiscard]] std::optional<FrameProfile> takeCompletedFrameProfile();
        [[nodiscard]] FrameProfile readFrameProfile() const;

        void enableSplitProfile(bool retainCompleted);
        [[nodiscard]] std::vector<SplitFrameProfile> takeCompletedSplitProfiles();
        [[nodiscard]] bool splitProfileEnabled() const { return this->split && !this->split->failed; }

        /// The motion images of the optical-flow chain, or nothing for the Lossless chain.
        [[nodiscard]] std::optional<OpticalFlowMotion> opticalFlowMotion() const {
            if (!this->opticalFlow)
                return std::nullopt;
            const auto motion = this->opticalFlow->motionImages();
            return OpticalFlowMotion{motion.dense, motion.competing, motion.extent, motion.format};
        }
        void enablePassStepProfile();
        [[nodiscard]] std::vector<PassStepSummary> takePassStepSummaries();
        [[nodiscard]] std::optional<CompletedBatchEnd> latestBatchEnd() const {
            return this->split && !this->split->failed ? this->split->latest : std::nullopt;
        }
        [[nodiscard]] std::optional<bool> previousBatchPending() const;
        void pollSplitProfiles();

        /// schedule a variable number of frames at explicit timestamps
        void scheduleFrames(std::span<const float> timestamps, size_t outputSet);

        /// update temporal history without generating output frames
        /// (see fgvk documentation)
        void scheduleFrameHistory();

        /// consume the timeline value of a source copy that got no batch (attached only)
        void abandonSourceFrame();
        /// after a failed schedule: an attached context whose batch was partly submitted cannot continue
        void markScheduleFailure();

        /// wait for all of this context's in-flight work
        [[nodiscard]] bool waitForIdle(uint64_t timeoutNs) const;
    private:
        // Attached (same device): no descriptors, nothing exported, and the first batch initializes.
        bool attached{};
        // Attached contexts initialize their own images on the first scheduled batch, not in the constructor.
        bool imagesInitialized{};
        // Set by a batch that was submitted before its schedule failed; the context then refuses work.
        bool batchSubmitted{};
        bool broken{};
        // Attached contexts record from the instance's pool; detached contexts keep the owned wrapper's pool.
        VkCommandPool commandPool{VK_NULL_HANDLE};
        std::mutex* commandPoolLock{};
        /// a command buffer for this context's recordings, from the pool this context was given
        [[nodiscard]] vk::CommandBuffer newCommandBuffer() const {
            if (this->commandPool == VK_NULL_HANDLE)
                return vk::CommandBuffer(this->ctx.vk);
            const std::lock_guard lock(*this->commandPoolLock);
            return vk::CommandBuffer(this->ctx.vk, this->commandPool);
        }
        void initializeImages();
        /// queue-family names for this context's ownership barriers (IGNORED when attached)
        [[nodiscard]] vk::SharedImageOwnership sharedOwnership() const {
            return vk::sharedImageOwnership(this->attached, this->ctx.vk.get().queueFamilyIndex());
        }

        const uint32_t outputSets;
        const size_t capacity;
        std::pair<vk::Image, vk::Image> sourceImages;
        std::vector<vk::Image> destImages;
        std::optional<vk::Image> blackImage;

        vk::TimelineSemaphore syncSemaphore; // imported
        vk::TimelineSemaphore prepassSemaphore;
        size_t idx{1};
        size_t fidx{0}; // real frame index

        // Per-phase recordings are reused every commandPhaseCount batches, and
        // waiting for batch n - inFlightDepth proves that they are idle.
        static constexpr size_t inFlightDepth = 3;
        static_assert(commandPhaseCount >= inFlightDepth);

        // Descriptor bindings repeat every lcm(2 source slots, 3 history slots).
        // Record lazily, once per phase and output; prepareWork serializes reuse.
        // Declared before recordings so query pools outlive referring commands.
        std::unique_ptr<FrameProfilingState> profiling;
        // Split boundaries share the recording lifetime rule above; each in-flight
        // slot remembers which frame and phase it ran, so its pool is read correctly.
        struct SplitBatch {
            uint64_t frame{};
            size_t phase{};
            bool generated{};
            bool valid{};
        };
        std::unique_ptr<SplitProfilingState> split;
        std::array<SplitBatch, inFlightDepth> splitBatches{};
        void recordSplitBatch(bool generated);
        void collectSplitProfiles(const std::array<bool, inFlightDepth>& signalled);
        // GP1 pass-step timestamps; needs split boundaries and shares their batch bookkeeping.
        std::unique_ptr<PassStepProfilingState> passSteps;
        void collectPassSteps(size_t phase);
        using RecordedCommands = std::array<std::optional<vk::CommandBuffer>, commandPhaseCount>;
        std::vector<RecordedCommands> cmdbufs;
        RecordedCommands prepassDependency;
        RecordedCommands sourceRelease;
        RecordedCommands opticalHistory;
        std::vector<vk::Fence> cmdbufFences; // one per in-flight batch slot
        std::array<bool, inFlightDepth> fenceScheduled{};
        std::vector<float> constantBufferTimestamps;

        /// fence of the batch that uses the current frame index
        [[nodiscard]] VkFence currentFence() const {
            return this->cmdbufFences.at(this->fidx % inFlightDepth).handle();
        }
        /// true from a batch's submission until prepareWork observes its fence
        [[nodiscard]] bool hasScheduledWork() const {
            return std::ranges::any_of(this->fenceScheduled, std::identity{});
        }

        void prepareWork(bool drainAll);
        const vk::CommandBuffer& recordPrepass(bool generated);
        const vk::CommandBuffer& recordSourceRelease();
        void schedulePrepass(VkFence completionFence, bool generated);

        Ctx ctx;

        // PQ conversion works in private linear scRGB images. Both are absent,
        // and every conversion stage is skipped, unless requiresPqConversion().
        std::optional<std::pair<vk::Image, vk::Image>> workingSourceImages;
        std::optional<std::vector<vk::Image>> workingDestImages;
        std::optional<ColorConversion> sourceColorConversion;
        std::optional<ColorConversion> destColorConversion;

        struct LosslessPrepass {
            LosslessPrepass(const Ctx& ctx, const std::pair<vk::Image, vk::Image>& sources);
            Mipmaps mipmaps;
            std::array<Alpha0, 7> alpha0;
            std::array<Alpha1, 7> alpha1;
            Beta0 beta0;
            Beta1 beta1;
        };
        std::optional<LosslessPrepass> lossless;
        std::optional<OpticalFlow> opticalFlow;
        struct Pass {
            std::vector<Gamma0> gamma0;
            std::vector<Gamma1> gamma1;

            std::vector<Delta0> delta0;
            std::vector<Delta1> delta1;
            std::vector<Generate> generate;
        };
        std::vector<Pass> passes;
    };

    constexpr auto previousWorkFenceTimeout = std::chrono::milliseconds(250);
    constexpr uint64_t previousWorkFenceTimeoutNs = static_cast<uint64_t>(
        std::chrono::duration_cast<std::chrono::nanoseconds>(
            previousWorkFenceTimeout
        ).count()
    );
}

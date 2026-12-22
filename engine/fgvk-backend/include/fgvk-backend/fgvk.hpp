/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include <cstdint>
#include <exception>
#include <filesystem>
#include <functional>
#include <memory>
#include <optional>
#include <span>
#include <string>
#include <utility>
#include <vector>

#include <vulkan/vulkan_core.h>

namespace vk {
    class Vulkan;
}

namespace fgvk::backend {

    // Dedicated OPAQUE_FD imports require the exporter and importer to create
    // identical images. Each usage includes the operations on both devices.
    inline constexpr VkImageUsageFlags sourceExchangeImageUsage =
        VK_IMAGE_USAGE_TRANSFER_DST_BIT | VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT;
    inline constexpr VkImageUsageFlags destinationExchangeImageUsage =
        VK_IMAGE_USAGE_TRANSFER_SRC_BIT | VK_IMAGE_USAGE_STORAGE_BIT | VK_IMAGE_USAGE_SAMPLED_BIT;

    /// Encoding of the images exchanged with the frame-generation backend.
    enum class FrameEncoding : uint8_t {
        Sdr8,
        SdrHighPrecision,
        ScRgbLinear,
        Hdr10Pq,
    };

    enum class Algorithm { Lossless, OpticalFlow };

    class [[gnu::visibility("default")]] ContextImpl;
    class [[gnu::visibility("default")]] InstanceImpl;

    using Context = ContextImpl;

    /// Diagnostic timings for the most recent completed generated-frame batch.
    /// GPU spans include commands/barriers; CPU submit times can overlap GPU work.
    struct FrameProfile {
        uint64_t backendFrameIndex{}; // Zero-based scheduled batch, including history-only steps.
        double cpuPreviousWaitUs{};
        double cpuPrepassSubmitUs{}; // Separate prepass; zero for a combined single-output submission.
        double cpuGenerationSubmitUs{}; // Includes preprocessing for a combined single-output submission.
        double gpuPrepassUs{};
        double gpuInputConversionUs{};
        double gpuMotionEstimationUs{};
        std::vector<double> gpuGeneratedUs;
        std::vector<double> gpuSynthesisUs;
        std::vector<double> gpuOutputConversionUs;
        double gpuSpanUs{};
        double cpuReadbackUs{}; // Automatic completed-batch collection only.
        uint32_t timestampValidBits{};
        float timestampPeriodNs{};
    };

    /// Non-draining GPU boundaries for one generated batch, converted to
    /// CLOCK_MONOTONIC nanoseconds. Zero means unknown.
    struct SplitFrameProfile {
        uint64_t backendFrameIndex{}; // Same zero-based batch index as FrameProfile.
        int64_t fgStartNs{};          // Prepass start, after the batch-order barrier.
        int64_t prepassEndNs{};       // Prepass end.
        int64_t generatedEndNs{};     // Source-release start: every generated output of this batch has completed.
        int64_t batchEndNs{};         // Source-release end.
    };

    /// The newest completed batch of a split-profiled context, read when its fence signalled.
    struct CompletedBatchEnd {
        uint64_t backendFrameIndex{}; // Same zero-based batch index as SplitFrameProfile.
        int64_t batchEndNs{};         // Source-release end, CLOCK_MONOTONIC nanoseconds.
    };

    /// One serial GPU step (GP1), aggregated over a window of generated batches. The step is the
    /// duration from the previous step's end to this step's end, in nanoseconds.
    struct PassStepSummary {
        std::string name;     // Prepass steps, then generated steps of the first output.
        uint32_t step{};      // Index of this step within its window, so windows concatenate unambiguously.
        uint64_t batches{};   // Generated batches in the window.
        int64_t p50Ns{};      // Nearest-rank median of the window.
        int64_t p95Ns{};      // Nearest-rank 95th percentile of the window.
    };

    /// Diagnostics: the optical-flow motion images of a context (see Instance::opticalFlowMotion).
    struct OpticalFlowMotion {
        VkImage dense{VK_NULL_HANDLE};     // rg: shift per texel, b: trust cost (SDR; zero for high precision)
        VkImage competing{VK_NULL_HANDLE}; // rg: best candidate shift, ba: second candidate shift
        VkExtent2D extent{};               // quarter resolution: the source size divided by 4, rounded up
        VkFormat format{VK_FORMAT_UNDEFINED};
    };

    ///
    /// Primitive exception class that deliveres a detailed error message
    ///
    class [[gnu::visibility("default")]] error : public std::runtime_error {
    public:
        ///
        /// Construct an error
        ///
        /// @param msg Error message.
        /// @param inner Inner exception.
        ///
        explicit error(const std::string &msg, const std::exception &inner);

        ///
        /// Construct an error
        ///
        /// @param msg Error message.
        ///
        explicit error(const std::string &msg);

        error(const error &) = default;
        error &operator=(const error &) = default;
        error(error &&) = default;
        error &operator=(error &&) = default;
        ~error() override;
    };

    /// Function type for picking a device based on its name and IDs
    using DevicePicker = std::function<bool(
        const std::string& deviceName,
        std::pair<const std::string&, const std::string&> ids, // (vendor ID, device ID) 0xXXXX format
        const std::optional<std::string>& pci // (bus:slot.func) if available, no padded zeros
    )>;

    ///
    /// Main entry point of the library
    ///
    class [[gnu::visibility("default")]] Instance {
    public:
        ///
        /// Create a fgvk instance
        ///
        /// @param devicePicker Function that picks a physical device based on some identifiers.
        /// @param shaderDllPath Path to Lossless.dll for the Lossless algorithm.
        /// @param allowLowPrecision Request supported FP16 shaders; false requires FP32.
        /// @param algorithm Interpolation algorithm for this instance.
        ///
        /// @throws backend::error on failure
        ///
        Instance(
            const DevicePicker& devicePicker,
            const std::filesystem::path& shaderDllPath,
            bool allowLowPrecision, Algorithm algorithm = Algorithm::Lossless
        );

        ///
        /// Create an attached instance: shaders and contexts live on the caller's device.
        ///
        /// The device is borrowed and must outlive this instance; nothing on it is created
        /// or destroyed except the shader registry and each context's own objects. Every
        /// call that schedules work submits to the device's queue, so it must run where
        /// the caller holds that queue (inside the application's present call).
        ///
        /// @param device The application's Vulkan device, wrapped with its queue family.
        /// @param shaderDllPath Path to Lossless.dll for the Lossless algorithm.
        /// @param allowLowPrecision Request supported FP16 shaders; false requires FP32.
        /// @param algorithm Interpolation algorithm for this instance.
        ///
        /// @throws backend::error on failure
        ///
        Instance(
            const vk::Vulkan& device,
            const std::filesystem::path& shaderDllPath,
            bool allowLowPrecision, Algorithm algorithm = Algorithm::Lossless
        );

        /// Whether this instance borrows the caller's device (see the attached constructor).
        [[nodiscard]] bool attached() const;

        ///
        /// Open a frame generation context.
        ///
        /// The VkFormat of the exchanged images is inferred from encoding:
        /// - Sdr8: VK_FORMAT_R8G8B8A8_UNORM
        /// - SdrHighPrecision, ScRgbLinear, Hdr10Pq: VK_FORMAT_R16G16B16A16_SFLOAT
        ///
        /// Hdr10Pq input is PQ BT.2020 and its output is written back as PQ;
        /// the model runs on linear scRGB BT.709 (80 nits per unit) in between.
        /// ScRgbLinear input and output are already linear scRGB.
        ///
        /// The application and library must keep track of the frame index. When the next frame
        /// is ready, signal the syncFd with one increment (with the first trigger being 1).
        /// Each generated frame will increment the semaphore by one:
        /// - Application signals 1 -> Start generating with (curr, next) source images
        /// - Library signals 2 -> First frame between (curr, next) is ready
        /// - Library signals N+1 -> N-th frame between (curr, next) is ready
        /// - Application signals N+2 -> Start generating with (next, curr) source images
        ///
        /// Context creation initializes image layouts; upload sources afterwards.
        /// Before signalling the input timeline, release uploaded sources to
        /// VK_QUEUE_FAMILY_EXTERNAL in GENERAL. The backend acquires both sources
        /// and releases them in GENERAL at batch completion (also for history).
        /// Acquire each generated output from EXTERNAL in GENERAL after its
        /// timeline wait, then perform any caller-owned layout transition.
        /// Source uploads and generated outputs fully overwrite their images:
        /// UNDEFINED transitions discard prior contents/ownership on reuse.
        /// Complete all previous reads before permitting that overwrite.
        ///
        /// Takes ownership of every supplied descriptor on entry, including when
        /// construction fails before an import. Pass distinct owned descriptors;
        /// the caller must neither close nor reuse them after this call.
        ///
        /// @param sourceFds Pair of file descriptors for the source images alternated between.
        /// @param destFds Vector with file descriptors to import output images from.
        /// @param syncFd File descriptor for the timeline semaphore used for synchronization.
        /// @param width Width of the images.
        /// @param height Height of the images.
        /// @param encoding Colour encoding of the exchanged images.
        /// @param flow Inverse motion Flow Scale after profile presets (1..4).
        /// @param perf Whether to enable performance mode.
        /// @param outputSets Number of equally sized, set-major groups of output images.
        /// @throws backend::error on failure
        ///
        Context& openContext(
            std::pair<int, int> sourceFds,
            const std::vector<int>& destFds,
            int syncFd,
            uint32_t width, uint32_t height,
            FrameEncoding encoding, float flow, bool perf, uint32_t outputSets = 1
        );

        ///
        /// Open a context on an attached instance: same-device images and timeline.
        ///
        /// The images and the timeline belong to the caller and must outlive the context.
        /// Sources and outputs keep the layouts and timeline protocol of the descriptor
        /// overload; ownership barriers use VK_QUEUE_FAMILY_IGNORED because no other device
        /// is involved. Nothing is submitted here: the first scheduled batch initializes
        /// the context's own images, after the caller's source copy for that frame.
        ///
        /// @param sources The two source images, alternated between, with the descriptor
        ///                overload's usage and transport format.
        /// @param destinations The generated output images in set-major order.
        /// @param outputSets Number of equally sized groups of output images.
        /// @param timeline The timeline semaphore shared with the caller (value 1 first).
        /// @throws backend::error on failure, or when this instance is not attached
        ///
        Context& openContext(
            std::pair<VkImage, VkImage> sources,
            std::span<const VkImage> destinations,
            VkSemaphore timeline,
            uint32_t width, uint32_t height,
            FrameEncoding encoding, float flow, bool perf, uint32_t outputSets = 1
        );

        ///
        /// Schedule a new set of generated frames.
        ///
        /// @param context Context to use.
        /// @throws backend::error on failure
        ///
        void scheduleFrames(Context& context);

        /// Enable diagnostic CPU clocks and GPU timestamps on a fresh context.
        /// Must precede its first schedule; ordinary contexts allocate no queries.
        /// collectCompleted reuses the next normal previous-work fence wait
        /// to collect each completed batch. It adds no wait or polling loop.
        void enableFrameProfiling(Context& context, bool collectCompleted = false);

        /// Consume a collected batch once; history/unsupported/unavailable
        /// observations return no sample. This performs no Vulkan operation.
        [[nodiscard]] std::optional<FrameProfile> takeCompletedFrameProfile(Context& context);

        /// Read the latest batch after the caller establishes GPU completion with
        /// its normal output wait. No extra fence wait or blocking query-result
        /// flag is added; unavailable queries fail. Readback is measurement overhead.
        [[nodiscard]] FrameProfile readFrameProfile(const Context& context) const;

        /// Enable non-draining split GPU boundaries on a fresh context. Must precede
        /// its first schedule. It adds no wait, drain, or schedule change: each
        /// batch is read only after its existing fence has signalled. Calibration
        /// or query failure logs one reason and leaves the context unchanged.
        /// retainCompleted keeps each completed generated batch for
        /// takeCompletedSplitProfiles (the diagnostics log); off keeps only the
        /// latest batch end for latestBatchEnd.
        void enableSplitProfile(Context& context, bool retainCompleted);

        /// Consume completed split samples oldest first. The queue is bounded to
        /// eight entries and drops its oldest sample. Performs no Vulkan operation.
        [[nodiscard]] std::vector<SplitFrameProfile> takeCompletedSplitProfiles(Context& context);

        /// Whether split boundaries are active on this context.
        [[nodiscard]] bool splitProfileEnabled(const Context& context) const;

        /// The newest batch whose fence was observed signalled, or nothing without
        /// split boundaries. Read from the same observation as the split samples;
        /// performs no Vulkan operation.
        [[nodiscard]] std::optional<CompletedBatchEnd> latestBatchEnd(const Context& context) const;

        /// Whether the most recently scheduled batch still runs on the GPU, from one
        /// non-blocking fence status query. Nothing before the context's first batch.
        /// Observes no completion, so it changes no state.
        [[nodiscard]] std::optional<bool> previousBatchPending(const Context& context) const;

        /// Read-only diagnostics: the optical-flow motion images of the newest scheduled batch, or nothing when the
        /// context does not run Algorithm::OpticalFlow. The contents belong to that batch once its release has
        /// signalled, and the next scheduled batch overwrites them. Performs no Vulkan operation.
        [[nodiscard]] std::optional<OpticalFlowMotion> opticalFlowMotion(const Context& context) const;

        /// Read the split boundaries of every in-flight batch that has already completed,
        /// from one non-blocking fence status query per scheduled slot (prepareWork itself
        /// observes only the slot it reuses, three batches back). Waits for nothing.
        /// @throws ls::vulkan_error when a status query fails
        void pollSplitProfiles(Context& context);

        /// Enable per-step GPU timestamps (GP1) on a fresh context that already enabled
        /// split profiling. Without split profiling it does nothing. Adds no wait: each
        /// batch's steps are read after its existing fence has signalled.
        /// @throws backend::error when the context was already scheduled or profiled
        void enablePassStepProfile(Context& context);

        /// Consume the completed step summaries, one per step per window of generated batches.
        /// Performs no Vulkan operation.
        [[nodiscard]] std::vector<PassStepSummary> takePassStepSummaries(Context& context);

        ///
        /// Schedule generated frames at explicit interpolation timestamps.
        ///
        /// Timestamps must be strictly increasing values between 0 and 1. The
        /// number of timestamps may not exceed the capacity of one output set.
        /// The caller must wait for all previous reads of that set before reuse.
        ///
        /// @param context Context to use.
        /// @param timestamps Normalized positions between the previous and current real frame.
        /// @param outputSet Zero-based group of destination images for this batch.
        /// @throws backend::error on failure
        ///
        void scheduleFrames(Context& context, std::span<const float> timestamps, size_t outputSet = 0);

        ///
        /// Update temporal model history without generating output frames.
        ///
        /// The caller must submit the source frame and signal its shared timeline
        /// value first. The shared pre-pass is then run so temporal feature maps,
        /// source-image parity, and synchronization remain aligned while the
        /// expensive per-output generation passes are skipped.
        ///
        /// @param context Context to advance.
        ///
        void scheduleFrameHistory(Context& context);

        ///
        /// Consume the timeline value of a source copy that will get no batch.
        ///
        /// An attached caller copies its source before scheduling, so a failed schedule
        /// leaves that copy's timeline value signalled with no batch behind it. Call this
        /// after such a failure, and only when the context is not broken. It advances the
        /// timeline and source-slot counters without GPU work, so the next batch waits on
        /// the value the caller's next copy signals.
        /// @throws backend::error when the context is broken or not attached
        ///
        void abandonSourceFrame(Context& context);

        /// Check whether the context's previously submitted work has completed
        /// without blocking.
        [[nodiscard]] bool contextReady(const Context& context) const;

        ///
        /// Close a frame generation context
        ///
        /// @param context Context to close.
        ///
        void closeContext(const Context& context);

        // Non-copyable and non-movable
        Instance(const Instance&) = delete;
        Instance& operator=(const Instance&) = delete;
        Instance(Instance&&) = delete;
        Instance& operator=(Instance&&) = delete;
        virtual ~Instance();
    private:
        void collectRetiredContexts();

        std::unique_ptr<InstanceImpl> m_impl;

        std::vector<std::unique_ptr<Context>> m_contexts;
        std::vector<std::unique_ptr<Context>> m_retiredContexts;
    };

    ///
    /// Retain private Vulkan objects for the remaining process lifetime.
    /// This works around Vulkan loader configurations where destroying a
    /// nested instance and device during layer unload is unsafe.
    /// The retained device submits no new work, but its driver resources remain
    /// allocated until the host process exits. Do not enable this before a
    /// backend context has successfully been attached to an application layer.
    ///
    void makeLeaking();

    /// The pipeline cache file shared by every game, under XDG_CACHE_HOME or ~/.cache. Give it to the device that an
    /// attached instance will borrow, so that the shaders it builds are saved and loaded there.
    [[nodiscard]] std::filesystem::path pipelineCacheFile();

}

/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

// Internal to the pacing recorder. Producers on game threads enqueue these fixed structs; the
// writer thread in present_records.cpp formats them into the text the analysers read. Nothing
// here formats, allocates or locks on the producer side, except the rare one-off text path.

#include "present_diagnostics.hpp"
#include "trace_recorder.hpp"

#include <array>
#include <cstddef>
#include <cstdint>
#include <optional>
#include <ostream>
#include <string>

namespace fgvk::layer::present_records {

using trace_recorder::RecordKind;
using trace_recorder::SlotPool;
using trace_recorder::TraceRecorder;
using Clock = present_diagnostics::Clock;
using LayerCall = present_diagnostics::LayerCall;

struct TextPayload {
    std::string* text{};
    size_t bytes{};
};

struct PacingWindowPayload {
    uint64_t context{};
    VkSwapchainKHR swapchain{};
    VkPresentModeKHR mode{};
    Clock::time_point finished{};
    size_t slot{};
    std::array<char, 16> wsi{};
    bool waylandObserver{};
};

struct PacingOutputPayload {
    uint64_t context{};
    VkSwapchainKHR swapchain{};
    present_diagnostics::PacingProfile::OutputSample sample{};
};

// PT4: one entry of a past presentation timing result, with the swapchain it was returned for.
struct PacingPastTimingPayload {
    VkSwapchainKHR swapchain{};
    present_diagnostics::PastTimingEntry entry{};
};
static_assert(sizeof(PacingPastTimingPayload) <= trace_recorder::payloadCapacity);

struct PacingSkipPayload {
    uint64_t context{};
    uint64_t source{};
    std::array<char, 16> reason{};
    Clock::time_point scheduled{};
    Clock::time_point now{};
};

struct PacingSourcePayload {
    uint64_t context{};
    VkSwapchainKHR swapchain{};
    uint32_t thread{};
    present_diagnostics::PacingProfile::SourceSample sample{};
};

struct PacingGpuPayload {
    uint64_t context{};
    uint64_t source{};
    uint64_t epoch{};
    uint64_t frame{};
    double previousWaitUs{};
    double prepassSubmitUs{};
    double generationSubmitUs{};
    double prepassUs{};
    double spanUs{};
    double readbackUs{};
    uint32_t outputs{};
    // Output counts above this are counted but not listed. framegen-vulkan caps generated frames at four.
    std::array<double, 16> generatedUs{};
};

struct PacingGpuSplitPayload {
    uint64_t context{};
    uint64_t source{};
    uint64_t backendFrame{};
    int64_t gameDoneNs{};
    int64_t sourceCopyEndNs{};
    int64_t fgStartNs{};
    int64_t prepassEndNs{};
    int64_t generatedEndNs{};
    int64_t batchEndNs{};
};

struct PacingGpuPassPayload {
    uint64_t context{};
    uint64_t batches{};
    int64_t p50Ns{};
    int64_t p95Ns{};
    uint32_t step{};
    std::array<char, 64> name{};
};

struct PacingOutputGpuPayload {
    uint64_t context{};
    uint64_t source{};
    bool available{};
    int64_t copyStartNs{};
    int64_t copyEndNs{};
    int64_t stagingStartNs{};
    int64_t stagingEndNs{};
    // FI2: the real-copy record's queue: true when the copy was submitted on the game queue at the call.
    bool gameQueue{};
    bool computeQueue{};
};

struct PacingPresentMarkerPayload {
    uint64_t context{};
    uint64_t source{};
    uint64_t feedback{};
    bool generated{};
    bool available{};
    int64_t markerStartNs{};
    int64_t markerEndNs{};
    int64_t submitStartNs{};
    int64_t submitEndNs{};
};

struct PacingAcquireDriverPayload {
    uint32_t thread{};
    uint64_t callId{};
    uint64_t attempt{};
    uint64_t timeout{};
    Clock::time_point started{};
    Clock::time_point finished{};
    VkResult result{};
    uint32_t imageIndex{};
};

struct PacingApplicationPayload {
    uint32_t thread{};
    uint64_t stream{};
    uint64_t ordinal{};
    uint64_t context{};
    uint64_t source{};
    VkSwapchainKHR swapchain{};
    present_diagnostics::ApplicationFrameApi api{};
    uint32_t imageIndex{};
    Clock::time_point started{};
    Clock::time_point finished{};
    std::optional<VkResult> result;
    std::optional<uint64_t> timeout;
    std::optional<Clock::duration> configurationUpdate;
    std::optional<Clock::duration> deferredJoin;
    uintptr_t caller{};
    uint64_t callId{};
    uint64_t lowerCalls{};
    Clock::duration lowerDuration{};
};

struct PacingWaitPayload {
    uint32_t thread{};
    VkSwapchainKHR swapchain{};
    present_diagnostics::PresentWaitApi api{};
    uint64_t presentId{};
    uint64_t timeout{};
    VkResult result{};
    Clock::time_point started{};
    Clock::time_point finished{};
};

// A copy submission with its semaphore lists. The lists exceed one record, so the payload is a slot.
struct CopySlot {
    uint64_t context{};
    uint64_t source{};
    VkSwapchainKHR swapchain{};
    bool generated{};
    uint32_t imageIndex{};
    uint32_t pass{};
    VkDevice device{};
    VkQueue queue{};
    VkCommandBuffer command{};
    Clock::time_point started{};
    Clock::time_point finished{};
    bool submitted{};
    VkSemaphore timelineWait{};
    uint64_t waitValue{};
    VkSemaphore timelineSignal{};
    uint64_t signalValue{};
    VkFence fence{};
    uint32_t thread{};
    size_t waitCount{};
    size_t signalCount{};
    std::array<VkSemaphore, 16> waits{};
    std::array<VkSemaphore, 16> signals{};
};

struct PacingCopyPayload {
    size_t slot{};
};

struct ApplicationWindowPayload {
    uint32_t thread{};
    uint64_t stream{};
    uintptr_t caller{};
    VkSwapchainKHR swapchain{};
    Clock::time_point finished{};
    size_t slot{};
};

struct PresentWaitWindowPayload {
    uint32_t thread{};
    uint64_t waiter{};
    VkDevice device{};
    VkSwapchainKHR swapchain{};
    present_diagnostics::PresentWaitApi api{};
    Clock::time_point finished{};
    size_t slot{};
};

struct PacingCallPayload {
    uint32_t thread{};
    LayerCall call{};
    Clock::time_point enter{};
    Clock::time_point exit{};
    VkResult result{};
    uint64_t presentId{};
    uint64_t timeoutNs{};
    uint64_t waitCount{};
    int64_t backlogNs{};
};

struct PacingCallWindowPayload {
    uint32_t thread{};
    LayerCall call{};
    uint64_t count{};
    int64_t sumNs{};
    int64_t maxNs{};
};

struct PacingAppFramePayload {
    uint32_t thread{};
    uint64_t context{};
    uint64_t source{};
    Clock::time_point enter{};
    Clock::time_point exit{};
    Clock::time_point previousExit{};
    int64_t insideLayer{};
    int64_t insideSubmit{};
    int64_t insideWait{};
    int64_t insideAcquire{};
};

struct PacingAcquirePayload {
    uint32_t thread{};
    Clock::time_point enter{};
    Clock::time_point exit{};
    bool host{};
    int64_t lockWaitNs{};
    uint64_t tailWaitValue{};
    int64_t tailSeenNs{};
};

struct ReflexMarkerPayload {
    uint32_t thread{};
    uint64_t presentId{};
    VkLatencyMarkerNV marker{};
    int64_t ns{};
    bool layer{};
    VkSwapchainKHR swapchain{};
};

struct ReflexSleepPayload {
    uint32_t thread{};
    Clock::time_point enter{};
    Clock::time_point exit{};
    VkResult result{};
};

struct ReflexModePayload {
    VkBool32 lowLatency{};
    VkBool32 boost{};
    uint32_t minimumIntervalUs{};
    VkResult result{};
};

// One driver Reflex frame report. The 14 report times are the driver's microsecond clock; nowNs is the steady clock at
// record time, the same base as the marker records' ns.
struct ReflexTimingPayload {
    uint32_t thread{};
    int64_t queryNs{};
    int64_t nowNs{};
    uint64_t presentId{};
    uint64_t inputUs{};
    uint64_t simStartUs{};
    uint64_t simEndUs{};
    uint64_t submitStartUs{};
    uint64_t submitEndUs{};
    uint64_t presentStartUs{};
    uint64_t presentEndUs{};
    uint64_t driverStartUs{};
    uint64_t driverEndUs{};
    uint64_t osQueueStartUs{};
    uint64_t osQueueEndUs{};
    uint64_t gpuStartUs{};
    uint64_t gpuEndUs{};
};

// RX1: one change of the game's submission frame tag on a queue, with the counts under the previous tag.
struct SubmitTagPayload {
    uint32_t thread{};
    int64_t nowNs{};
    VkQueue queue{};
    uint64_t presentId{};
    uint64_t previousId{};
    uint64_t submits{};
    uint64_t untagged{};
};
static_assert(sizeof(SubmitTagPayload) <= trace_recorder::payloadCapacity);

// GQ1: one game frame on one queue, from timestamps around the game's own submits. gpu_start_ns - submit_ns is the
// frame's queue wait on that queue. GPU times are 0 when available is 0.
struct QueueFramePayload {
    VkQueue queue{};
    uint32_t family{};
    uint32_t available{};
    uint64_t presentId{};
    uint64_t submits{};
    int64_t submitNs{};
    int64_t lastSubmitNs{};
    int64_t gpuStartNs{};
    int64_t gpuEndNs{};
    bool perSubmit{};
};
static_assert(sizeof(QueueFramePayload) <= trace_recorder::payloadCapacity);

struct LiveSourcePayload {
    VkSwapchainKHR swapchain{};
    uint64_t context{}, source{}, reflexId{}, enteredNs{};
};

struct LiveModePayload {
    uint64_t context{}, firstSource{};
    size_t multiplier{};
};

struct WaylandSamplePayload {
    uint64_t token{};
    present_diagnostics::WaylandSample sample{};
};

struct WaylandGapPayload {
    uint64_t token{};
    uint64_t lost{};
};

// The slots and the recorder that every producer shares. Created once by initialize().
struct Pools {
    SlotPool<present_diagnostics::PacingProfile::Window, 4> pacingWindows;
    SlotPool<CopySlot, 16> copies;
    SlotPool<present_diagnostics::ApplicationFrameTiming::Window, 8> applicationWindows;
    SlotPool<present_diagnostics::ApplicationPresentWait::Window, 8> presentWaitWindows;
};

/// The recorder, or null before initialize(). Producers never create it.
[[nodiscard]] TraceRecorder* activeRecorder() noexcept;
/// The slot pools, or null before initialize().
[[nodiscard]] Pools* activePools() noexcept;

/// Enqueues one payload, or returns false when the recorder is not initialised or the queue is full.
template<class Payload>
bool enqueue(const RecordKind kind, const Payload& payload) noexcept {
    if (auto* recorder = activeRecorder()) return recorder->record(kind, payload);
    return false;
}

/// Formats one output sample, its PT4 timing fields last, into the text the analysers read, on the writer thread.
void formatPacingOutput(const PacingOutputPayload& payload, std::ostream& line);
/// Formats one past presentation timing entry (PT4) into one pacing-profile-past-timing line, on the writer thread.
void formatPacingPastTiming(const PacingPastTimingPayload& payload, std::ostream& line);
/// Formats one window into the text the analysers read, on the writer thread.
void formatPacingWindow(const PacingWindowPayload& payload,
    const present_diagnostics::PacingProfile::Window& window, std::ostream& line);
void formatApplicationWindow(const ApplicationWindowPayload& payload,
    const present_diagnostics::ApplicationFrameTiming::Window& window, std::ostream& line);
void formatPresentWaitWindow(const PresentWaitWindowPayload& payload,
    const present_diagnostics::ApplicationPresentWait::Window& window, std::ostream& line);

/// Creates the recorder, slot pools, sink and writer thread once. Only the pacing profile calls it.
void initialize() noexcept;
/// Writes every queued record now, on the calling thread. Test hook and process exit.
void flushRecords() noexcept;
/// Rare one-off text: queued as an owned string the writer frees after writing.
void writeText(std::string text) noexcept;
/// Remembers a thread the writer should sample from /proc once per second as a deferred worker.
void registerWorkerThread(uint32_t thread) noexcept;
/// Adds one display-probe cost sample to the recorder record's per-second maximum and sum.
void noteDisplayProbeCost(uint64_t nanoseconds) noexcept;

}

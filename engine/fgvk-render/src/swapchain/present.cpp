/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "swapchain/swapchain.hpp"
#include "swapchain/create_policy.hpp"
#include "swapchain/inline_generation.hpp"
#include "swapchain/present/internal.hpp"
#include "swapchain/retirement.hpp"
#include "fgvk-common/helpers/errors.hpp"
#include "fgvk-common/vulkan/command_buffer.hpp"
#include "fgvk-common/vulkan/image.hpp"
#include "fgvk-common/vulkan/semaphore.hpp"
#include "fgvk-common/vulkan/vulkan.hpp"
#include "present_diagnostics.hpp"
#include "presentation_policy.hpp"
#include "pnext_chain.hpp"
#include "wayland_presentation_feedback.hpp"
#include "x11_refresh.hpp"

#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <exception>
#include <iostream>
#include <locale>
#include <optional>
#include <sstream>
#include <span>
#include <thread>
#include <utility>
#include <vector>

#include <vulkan/vulkan_core.h>

using namespace fgvk;
using namespace fgvk::layer;

using namespace fgvk::layer::present_detail;

namespace {
#if defined(VK_KHR_present_id2)
// The application's present-ID nodes (VkPresentIdKHR or VkPresentId2KHR): the largest
// non-zero ID and whether it came from VkPresentId2KHR.
struct ApplicationPresentIds {
    std::optional<uint64_t> id;
    bool id2{};
};
ApplicationPresentIds applicationPresentIds(const void* chain) {
    ApplicationPresentIds found;
    for (auto* node = static_cast<const VkBaseInStructure*>(chain); node; node = node->pNext) {
        // VkPresentIdKHR and VkPresentId2KHR share {sType, pNext, swapchainCount, pPresentIds}.
        if (node->sType != VK_STRUCTURE_TYPE_PRESENT_ID_KHR && node->sType != VK_STRUCTURE_TYPE_PRESENT_ID_2_KHR)
            continue;
        const auto* ids = reinterpret_cast<const VkPresentId2KHR*>(node);
        if (ids->swapchainCount >= 1 && ids->pPresentIds && ids->pPresentIds[0] &&
                (!found.id || ids->pPresentIds[0] > *found.id)) {
            found.id = ids->pPresentIds[0];
            found.id2 = node->sType == VK_STRUCTURE_TYPE_PRESENT_ID_2_KHR;
        }
    }
    return found;
}
#endif

// Once per process: the first present ID token of the release gate (diagnostics only).
void noteFirstPresentIdReleaseToken() {
    static std::atomic_bool logged{false};
    if (!logged.exchange(true, std::memory_order_relaxed))
        std::clog << "framegen-vulkan: release gate: present-id tokens active\n";
}
}

void Swapchain::PresentInvocation::waitForOutput(
        const DiagnosticsClock::time_point deadline) const {
    const auto waitStarted = DiagnosticsClock::now();
    const bool readyPacing = this->readyOutputPacing || this->capReadyOutputPacing;
    auto effectiveDeadline = readyPacing && this->previousOutput
        ? std::max(deadline, *this->previousOutput + this->pacedOutputs->interval) : deadline;
    std::this_thread::sleep_until(effectiveDeadline);
    const auto finished = DiagnosticsClock::now();
    this->outputWait += finished - waitStarted;
    if (this->profiler) this->profiler->wait(present_diagnostics::PacingProfile::OutputWakeLateness,
        finished - std::max(effectiveDeadline, waitStarted));
    if (readyPacing)
        this->previousOutput = finished;
    // Intentional pacing sleep is not present work. Excluding it keeps the
    // phase timing from reporting a capped frame as slow GPU work.
    this->started += finishPhaseTimer(waitStarted);
}

std::optional<bool> Swapchain::previousBatchBusy() const {
    if (!this->instance || this->destinationImages.empty()) return std::nullopt;
    try {
        return this->instance->previousBatchPending(this->ctx.get());
    } catch (const std::exception&) {
        // A failed status query is no observation: the hold keeps its value for this present.
        return std::nullopt;
    }
}

void Swapchain::resetGpuRelease() noexcept {
    this->gpuPredictor.reset();
    this->gpuStepping.reset();
    this->gpuArmed.reset();
}

// GPU release of the capped present that arrived at `arrival` (L5, low_latency.hpp). The frame's
// release token returned to the application at some time after the previous present (its wait
// hook, release_gate.hpp noteReturned). That return is the frame's release time: it is observed with
// this arrival, and the newest backend batch end is observed too. The release of the next frame is
// then predicted, to be armed on this present's token. Without split timestamps the stepping hold
// runs on a non-blocking fence query instead. Inactive presents reset both. Nothing waits here.
Swapchain::GpuRelease Swapchain::stepGpuRelease(const bool active,
        const std::chrono::steady_clock::time_point arrival,
        const std::chrono::steady_clock::duration capInterval) {
    using Clock = std::chrono::steady_clock;
    const auto returned = this->releaseGate.takeReturnedAt();
    const auto armed = std::exchange(this->gpuArmed, std::nullopt);
    const auto previousArrival = std::exchange(this->gpuPreviousArrival, arrival);
    const bool hasBackend = this->instance && !this->destinationImages.empty();
    if (!active || !hasBackend || capInterval <= Clock::duration::zero()) {
        this->resetGpuRelease();
        if (this->pacingProfile) this->pacingProfile->gpuRelease(GpuReleaseMode::Off, std::nullopt);
        return {};
    }
    // The return of this frame's token lies after the previous present and not after this arrival.
    const bool timed = returned && previousArrival && *returned > *previousArrival && *returned <= arrival;
    if (this->instance->splitProfileEnabled(this->ctx.get())) {
        if (!this->gpuPredictor) this->gpuPredictor.emplace(capInterval);
        auto& predictor = *this->gpuPredictor;
        this->gpuStepping.reset();
        // The batch index this present's source takes when it is scheduled.
        const uint64_t batch = this->frameState.backendFrameIndex;
        std::optional<Clock::duration> hold;
        if (timed) {
            if (armed) hold = std::max(*armed - *returned, Clock::duration::zero());
            if (const auto lead = predictor.observeArrival(batch, *returned, arrival, capInterval,
                    armed.has_value());
                    lead && this->pacingProfile)
                this->pacingProfile->gpuPrevEnd(*lead);
        }
        try {
            this->instance->pollSplitProfiles(this->ctx.get());
        } catch (const std::exception&) {
            // A failed status query is no observation; the next present polls again.
        }
        if (const auto end = this->instance->latestBatchEnd(this->ctx.get())) {
            const Clock::time_point endAt{Clock::duration{end->batchEndNs}};
            if (const auto lead = predictor.observeBatchEnd(end->backendFrameIndex, endAt, capInterval);
                    lead && this->pacingProfile)
                this->pacingProfile->gpuPrevEnd(*lead);
        }
        // The next frame's source takes the batch after this one, if this present schedules one.
        const auto release = predictor.release(batch + 1);
        this->gpuArmed = release;
        // Without a fresh enough batch end nothing is armed: the log says so instead of `pred`.
        const auto mode = release ? GpuReleaseMode::Predicted : GpuReleaseMode::Waiting;
        if (this->pacingProfile) this->pacingProfile->gpuRelease(mode, hold);
        return {mode, GpuHold{release, Clock::duration::zero()}};
    }
    this->gpuPredictor.reset();
    if (const auto busy = this->previousBatchBusy()) this->gpuStepping.observe(*busy, capInterval);
    const auto hold = this->gpuStepping.hold();
    if (this->pacingProfile) this->pacingProfile->gpuRelease(GpuReleaseMode::Fence, hold);
    return {GpuReleaseMode::Fence, GpuHold{std::nullopt, hold}};
}

void Swapchain::beginSourceDiagnostics(VkSwapchainKHR swapchain, DiagnosticsClock::time_point livePresentEntered) {
    // Keep source IDs for GPU lead samples with or without profiling.
    ++this->sourceSerial;
    if (livePresentEntered != DiagnosticsClock::time_point{}) {
        const size_t multiplier = effectiveFrameGenerationEnabled(this->profile)
            ? this->profile.multiplier : 0;
        auto& previous = this->diagnosticsState.liveMultiplier;
        if (previous != multiplier && present_diagnostics::recordLiveMode(
                this->diagnosticsState.contextId, this->sourceSerial, multiplier))
            previous = multiplier;
        present_diagnostics::recordLiveSource(swapchain, this->diagnosticsState.contextId,
            this->sourceSerial, this->reflexPresentId, livePresentEntered);
    }
    if (this->pacingProfile) {
        this->pacingProfile->beginSource(DiagnosticsClock::now());
        present_diagnostics::bindApplicationPresentSource(this->diagnosticsState.contextId,
            this->pacingProfile->sourceOrdinal());
    }
    if (this->pacingProfile && present_diagnostics::pacingGpuProfileEnabled() &&
            this->instance && !this->destinationImages.empty()) {
        // Already collected after the backend's normal previous-work fence
        // wait. Consuming the sample adds no Vulkan query or GPU wait here.
        if (auto gpu = this->instance->takeCompletedFrameProfile(this->ctx.get())) {
            using Profile = present_diagnostics::PacingProfile;
            if (present_diagnostics::pacingFrameTraceEnabled())
                present_diagnostics::logPacingGpuFrame(this->diagnosticsState.contextId,
                    this->pacingProfile->sourceForBackend(gpu->backendFrameIndex),
                    this->pacingProfile->backendGeneration(), gpu->backendFrameIndex,
                    gpu->cpuPreviousWaitUs, gpu->cpuPrepassSubmitUs, gpu->cpuGenerationSubmitUs,
                    gpu->gpuPrepassUs, gpu->gpuSpanUs, gpu->cpuReadbackUs, gpu->gpuGeneratedUs);
            this->pacingProfile->gpuMicroseconds(Profile::GpuPrepass, gpu->gpuPrepassUs);
            double generatedUs{};
            for (const double outputUs : gpu->gpuGeneratedUs) {
                generatedUs += outputUs;
                this->pacingProfile->gpuMicroseconds(Profile::GpuOutput, outputUs);
            }
            this->pacingProfile->gpuMicroseconds(Profile::GpuGeneration, generatedUs);
            this->pacingProfile->gpuMicroseconds(Profile::GpuSpan, gpu->gpuSpanUs);
            this->pacingProfile->gpuMicroseconds(Profile::GpuReadback, gpu->cpuReadbackUs);
        }
    }
    if (this->pacingProfile && present_diagnostics::pacingGpuSplitProfileEnabled() && present_diagnostics::pacingDetailEnabled() &&
            this->instance && !this->destinationImages.empty()) {
        // Samples were collected after their fences signalled; reading them adds no GPU wait. The
        // backend half can complete before the render half is collected (the L5 poll reads batches
        // as soon as they finish), so a sample waits up to splitRenderWaitPresents presents for it.
        for (const auto& split : this->instance->takeCompletedSplitProfiles(this->ctx.get()))
            this->splitAwaitingRender.push_back({split, 0});
        std::erase_if(this->splitAwaitingRender, [this](auto& pending) {
            const auto& split = pending.first;
            const auto source = this->pacingProfile->sourceForBackend(split.backendFrameIndex);
            const auto render = this->findRenderSplitHalf(source);
            if (render.gameDoneNs == 0 && source != 0 && pending.second++ < splitRenderWaitPresents)
                return false;
            present_diagnostics::logPacingGpuSplitFrame(this->diagnosticsState.contextId,
                source, split.backendFrameIndex,
                render.gameDoneNs, render.sourceCopyEndNs,
                split.fgStartNs, split.prepassEndNs, split.generatedEndNs, split.batchEndNs);
            return true;
        });
        // One record per step per window of generated batches. Each summary carries its own step index.
        if (present_diagnostics::pacingGpuPassProfileEnabled()) {
            for (const auto& pass : this->instance->takePassStepSummaries(this->ctx.get()))
                present_diagnostics::logPacingGpuPass(this->diagnosticsState.contextId, pass.step,
                    pass.name, pass.batches, pass.p50Ns, pass.p95Ns);
        }
    }
}

void Swapchain::updatePresentTiming(const vk::Vulkan& vk, VkSwapchainKHR swapchain) {
#if defined(VK_EXT_present_timing) && defined(VK_KHR_present_id2)
    if (this->info.ownedPresentTiming && !this->presentTimingInitialized &&
            this->info.presentMode == VK_PRESENT_MODE_FIFO_KHR) {
        this->presentTimingInitialized = true;
        const auto get = [&](const char* name) { return vk.fi().GetDeviceProcAddr(vk.dev(), name); };
        const bool enabled = this->presentTiming.initialize(vk.dev(), swapchain, {
            .setSize = reinterpret_cast<PFN_vkSetSwapchainPresentTimingQueueSizeEXT>(get("vkSetSwapchainPresentTimingQueueSizeEXT")),
            .properties = reinterpret_cast<PFN_vkGetSwapchainTimingPropertiesEXT>(get("vkGetSwapchainTimingPropertiesEXT")),
            .domains = reinterpret_cast<PFN_vkGetSwapchainTimeDomainPropertiesEXT>(get("vkGetSwapchainTimeDomainPropertiesEXT")),
            .past = reinterpret_cast<PFN_vkGetPastPresentationTimingEXT>(get("vkGetPastPresentationTimingEXT")),
            .calibrate = reinterpret_cast<PFN_vkGetCalibratedTimestampsKHR>(get("vkGetCalibratedTimestampsKHR")),
        }, this->info.ownedPresentTimingTargetStage);
        std::clog << "framegen-vulkan: presentation timing initialized; owner=renderer; "
                     "transport=VK_EXT_present_timing; active=" << enabled << '\n';
    }
    const bool hadPresentTiming = this->presentTiming.active();
    this->presentTiming.update(this->wsiPresentTimeline, this->frameState.realFrameIndex);
    if (hadPresentTiming && !this->presentTiming.active())
        std::clog << "framegen-vulkan: presentation timing fallback; owner=renderer; "
                     "transport=VK_EXT_present_timing; reason=feedback-or-clock-unavailable\n";
#endif
}

void Swapchain::observePresentMode(const void* nextChain, const void* lowerNextChain) {
    for (auto* node = static_cast<const VkBaseInStructure*>(lowerNextChain); node; node = node->pNext) {
        if (node->sType == VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_EXT) {
            const auto* modes = reinterpret_cast<const VkSwapchainPresentModeInfoEXT*>(node);
            if (modes->swapchainCount == 1 && modes->pPresentModes &&
                    this->currentPresentMode != modes->pPresentModes[0]) {
                // A per-present mode change (in-game VSync toggle) starts a new
                // output clock; batches already admitted keep the mode they were sent with.
                this->currentPresentMode = modes->pPresentModes[0];
                this->realFramePacer.resetOutputs();
            }
        }
    }
    {
        // -1: no per-present mode, the previous mode still applies.
        const auto chainMode = [](const void* chain) -> int64_t {
            const auto found = present_diagnostics::applicationPresentMode(
                VK_PRESENT_MODE_MAX_ENUM_KHR, chain);
            if (!found.dynamic) return -1;
            return found.mode < 0 ? VK_PRESENT_MODE_MAX_ENUM_KHR : found.mode;
        };
        const int64_t applicationMode = chainMode(nextChain);
        const int64_t realMode = chainMode(lowerNextChain);
        if (this->pacingProfile)
            this->pacingProfile->presentModes(applicationMode, realMode, this->info.presentMode);
        if (applicationMode != this->loggedApplicationPresentMode ||
                realMode != this->loggedRealPresentMode) {
            this->loggedApplicationPresentMode = applicationMode;
            this->loggedRealPresentMode = realMode;
            std::cerr << "framegen-vulkan: per-present mode: context=" << this->diagnosticsState.contextId
                      << " swapchain_present_mode=" << static_cast<int64_t>(this->info.presentMode)
                      << " application_present_mode=" << applicationMode
                      << " real_present_mode=" << realMode
                      << " tracked_present_mode=" << static_cast<int64_t>(this->currentPresentMode)
                      << " (-1 = none, create-time mode applies)\n";
        }
    }
#if defined(VK_EXT_present_timing) && defined(VK_KHR_present_id2)
    this->presentTiming.observePresentMode(lowerNextChain);
#endif
}

using PacingProfile = present_diagnostics::PacingProfile;

struct Swapchain::ProfileCompletion {
    Swapchain& owner;
    VkSwapchainKHR swapchain;
    ~ProfileCompletion() {
        if (!owner.pacingProfile) return;
        const auto now = DiagnosticsClock::now();
        if (present_diagnostics::pacingFrameTraceEnabled())
            present_diagnostics::logPacingSource(owner.diagnosticsState.contextId, swapchain,
                owner.pacingProfile->sourceSample(now));
        // The worker's real polls for a lower image (see DeferredPresent::takeWorkerRealPollCounts).
        // And the relative targets the worker forwarded (see DeferredPresent::takeTimingRelativeCounts).
        // And the absolute shares and application target kinds (see DeferredPresent::takeTimingAbsoluteCounts).
        if (owner.deferredPresent) {
            owner.pacingProfile->workerRealPollCounts(owner.deferredPresent->takeWorkerRealPollCounts());
            owner.pacingProfile->timingRelativeCounts(owner.deferredPresent->takeTimingRelativeCounts());
            owner.pacingProfile->timingAbsoluteCounts(owner.deferredPresent->takeTimingAbsoluteCounts());
        }
        const auto window = owner.pacingProfile->finishSource(now);
        if (window) present_diagnostics::logPacingProfile(
            owner.diagnosticsState.contextId, owner.currentPresentMode, now, *window, swapchain,
            surfaceOriginName(owner.info.surfaceOrigin), static_cast<bool>(owner.info.waylandPresentation));
        owner.pacingProfile->publicationCost(DiagnosticsClock::now() - now);
    }
};

struct Swapchain::ReleaseArm {
    const ReleaseGateOwner& gate;
    VkQueue queue;
    VkSwapchainKHR swapchain;
    std::optional<DiagnosticsClock::time_point> deadline;
    std::optional<uint64_t> presentId;
    // The GPU hold of this token (L5); empty keeps the release at the deadline.
    GpuHold gpu;
    ~ReleaseArm() {
        if (!deadline) return;
        try {
            if (presentId) {
                noteFirstPresentIdReleaseToken();
                gate.recordPresentId(swapchain, *presentId, *deadline, gpu);
            } else {
                gate.arm(queue, *deadline, gpu);
            }
        } catch (...) {}
    }
};

struct Swapchain::TrueFifoCompletion {
    const ReleaseGateOwner& gate;
    PacingProfile* profiler;
    // Consumed with the worker's behind flag only for a FIFO wait in this present; empty otherwise.
    ReleaseGate::Release fifoWait;
    ~TrueFifoCompletion() {
        const auto waited = fifoWait.fifoBehind
            ? ReleaseGate::waitForFifo(fifoWait, DiagnosticsClock::now() + ReleaseGate::maxDelay)
            : DiagnosticsClock::duration{};
        const DiagnosticsClock::duration held{static_cast<DiagnosticsClock::rep>(gate.takeFifoHoldNs())};
        if (profiler && waited + held > DiagnosticsClock::duration::zero())
            profiler->wait(PacingProfile::TrueFifoHold, waited + held);
    }
};

struct Swapchain::SourceCapCompletion {
    std::optional<DiagnosticsClock::time_point> deadline;
    PacingProfile* profiler;
    ~SourceCapCompletion() {
        if (deadline) {
            const auto waitStarted = profiler ? DiagnosticsClock::now() : DiagnosticsClock::time_point{};
            std::this_thread::sleep_until(*deadline);
            if (profiler) {
                const auto finished = DiagnosticsClock::now();
                profiler->wait(PacingProfile::SourceCapWait, finished - waitStarted);
                profiler->wait(PacingProfile::SourceCapWakeLateness,
                    finished - std::max(*deadline, waitStarted));
                profiler->wait(PacingProfile::SourceDeadlineLateness,
                    std::max(DiagnosticsClock::duration{}, finished - *deadline));
            }
        }
    }
};

struct Swapchain::OutputWaitObservation {
    RealFramePacer& pacer;
    const PresentInvocation& invocation;
    PacingProfile* profiler;
    const bool& detachedOutput;
    ~OutputWaitObservation() {
        pacer.recordOutputWait(invocation.outputWait, detachedOutput,
            invocation.pacedOutputs.has_value());
        if (profiler) {
            profiler->wait(PacingProfile::ReadinessWait, invocation.readinessWait);
            profiler->wait(PacingProfile::OutputWait, invocation.outputWait - invocation.readinessWait);
            profiler->pacedBatch(invocation.readyOutputPacing,
                invocation.pacedOutputs.has_value() && !invocation.readyOutputPacing);
            if (invocation.pacedOutputs) profiler->wait(PacingProfile::PlannedOutputInterval,
                invocation.pacedOutputs->interval);
        }
    }
};

VkResult Swapchain::present(const vk::Vulkan& vk,
        const VkQueue queue, const VkSwapchainKHR swapchain,
        void* nextChain, const uint32_t imageIndex,
        const std::span<const VkSemaphore> waitSemaphores,
        const DiagnosticsClock::time_point livePresentEntered,
        InternalPresentImage* const internal) {
    // The descriptor is visible to this call only. Clear it on every return and exception.
    struct InternalPresentBinding {
        InternalPresentImage*& slot;
        ~InternalPresentBinding() { slot = nullptr; }
    } internalBinding{this->internalPresent};
    this->internalPresent = internal;
    // No application chain has reached a lower present yet in this call.
    this->applicationChainHandedOff = false;
    // This application present's Reflex ID, taken once. The lower marker sink is filled at the first present.
    if (!this->reflexAttribution) {
        this->reflexAttribution = ReflexPresentAttributionRegistry::get(swapchain);
        this->reflexMarkers = ReflexMarkerSink{
            .device = vk.dev(),
            .mark = reinterpret_cast<PFN_vkSetLatencyMarkerNV>(
                vk.fi().GetDeviceProcAddr(vk.dev(), "vkSetLatencyMarkerNV")),
            .record = &present_diagnostics::recordLayerReflexMarker,
            .attribution = this->reflexAttribution,
        };
    }
    this->reflexPresentId = this->reflexAttribution->takeApplicationPresent();
    // Diagnostics only: marks this swapchain's pacing window as using internal images.
    if (internal && this->pacingProfile) this->pacingProfile->internalImagesActive();
    if (internal && internal->applicationIndex != imageIndex)
        throw ls::vulkan_error(VK_ERROR_VALIDATION_FAILED_EXT,
            "internal image descriptor does not match the presented index");
    this->ensureInternalPresentSlots(vk);
    // Applications may acquire several images before their first present.
    // Such a caller can reach another present without an intervening acquire
    // to observe the retained operation's error. Return its current image and
    // consume the current waits exactly once before propagating that error.
    // A previous present's token must not attach to an unrelated submit.
    ReleaseGate::disarm();
    // This thread's last timeline submit on the presenting queue, taken before any work
    // of this present (release_gate.hpp, SubmitMark).
    const auto lastSubmit = ReleaseGate::takeSubmitMark(queue);
    const auto deferred = this->completeDeferredPresentRetainingOverlap();
    this->deferredOutputQueuedThisFrame = false;
    if (deferred < 0) {
        const VkPresentInfoKHR original{
            .sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR, .pNext = nextChain,
            .waitSemaphoreCount = static_cast<uint32_t>(waitSemaphores.size()),
            .pWaitSemaphores = waitSemaphores.data(), .swapchainCount = 1,
            .pSwapchains = &swapchain, .pImageIndices = &imageIndex,
        };
        const auto drained = this->queuePresentWithRetirementFence(vk, queue, original,
            {.applicationImage = true});
        return drained < 0 ? drained : deferred;
    }
    // Guards run in reverse declaration order, including on early returns.
    // Finish profiling after the output wait, cap sleep, FIFO hold and release arm.
    ProfileCompletion profileCompletion{*this, swapchain};
    this->beginSourceDiagnostics(swapchain, livePresentEntered);
    const DiagnosticsContextScope diagnosticsContext(
        this->diagnosticsState.contextId, this->pacingProfile.get()
    );
    this->bridgeOutputBatchSize = 1;
    this->outputSourceDeadline.reset();
    this->updatePresentTiming(vk, swapchain);
    // Match the immutable create-time choice. Ordered SDR filters the
    // application's dynamic MAILBOX override so the private transport stays ordered.
    // Feedback cannot change the game-owned swapchain's creation contract.
    // Build a filtered copy of the present-chain prefix: Vulkan input chains
    // are const and may be shared or stored in read-only memory.
    const FilteredPresentPNextChain filteredPresentChain(
        nextChain, this->privateOrderedTransport
    );
    if (!filteredPresentChain.valid()) {
        throw ls::vulkan_error(
            VK_ERROR_UNKNOWN,
            "cannot safely filter an unknown VkPresentInfoKHR pNext prefix "
            "structure (sType=" + std::to_string(
                static_cast<int>(
                    filteredPresentChain.unsupportedStructureType()
                )
            ) + ")"
        );
    }
    const void* const lowerNextChain = filteredPresentChain.head();
#if defined(VK_KHR_present_id2)
    // The application's own present ID, when its chain attached one.
    const auto applicationIds = applicationPresentIds(nextChain);
#endif
#if defined(VK_KHR_present_id2) && defined(VK_KHR_present_wait2) && defined(VK_KHR_present_wait)
    if (this->info.applicationPresentFeedback) {
        if (this->presentFeedback.observeApplicationId(applicationIds.id, applicationIds.id2))
            std::clog << "framegen-vulkan: present feedback probe: state=following reason=application-ids\n";
        if (const auto target = this->presentFeedback.pollTarget()) {
            // The application's own ID. The worker's registry answers a timeout-0 poll for an
            // ID it still holds (its real is not yet presented) without any driver call.
            // Without the driver function there is no poll at all.
            const bool id2 = this->presentFeedback.pollTargetIsId2();
            if (id2 && !this->presentWait2)
                this->presentWait2 = reinterpret_cast<PFN_vkWaitForPresent2KHR>(
                    vk.fi().GetDeviceProcAddr(vk.dev(), "vkWaitForPresent2KHR"));
            if (!id2 && !this->presentWait1)
                this->presentWait1 = reinterpret_cast<PFN_vkWaitForPresentKHR>(
                    vk.fi().GetDeviceProcAddr(vk.dev(), "vkWaitForPresentKHR"));
            const bool polled = id2 ? this->presentWait2 != nullptr : this->presentWait1 != nullptr;
            if (polled) {
                // The lower ID of the application's present (the translation under the on-screen gate).
                const auto waited = DeferredPresent::waitForPresent(vk.dev(), swapchain, *target, 0,
                    [&](const uint64_t lowerId, const uint64_t timeout) {
                        if (id2) {
                            const VkPresentWait2InfoKHR wait{.sType = VK_STRUCTURE_TYPE_PRESENT_WAIT_2_INFO_KHR, .presentId = lowerId, .timeout = timeout};
                            return this->presentWait2(vk.dev(), swapchain, &wait);
                        }
                        return this->presentWait1(vk.dev(), swapchain, lowerId, timeout);
                    }, false);
                const auto poll = waited == VK_SUCCESS || waited == VK_SUBOPTIMAL_KHR ? PresentFeedbackProbe::PollResult::Success
                    : waited == VK_TIMEOUT || waited == VK_NOT_READY ? PresentFeedbackProbe::PollResult::Timeout
                    : PresentFeedbackProbe::PollResult::Error;
                if (this->presentFeedback.pollResult(*target, poll))
                    std::clog << "framegen-vulkan: present feedback probe: state=confirmed polls="
                              << this->presentFeedback.successes() << " id=" << *target << '\n';
                if (poll == PresentFeedbackProbe::PollResult::Error)
                    std::clog << "framegen-vulkan: present feedback probe: state=stopped reason=error result="
                              << static_cast<int>(waited) << '\n';
            }
        }
    }
#endif
    this->observePresentMode(nextChain, lowerNextChain);
    const bool directUnthrottled = directUnthrottledPresentation(
        this->currentPresentMode);

    // Moved to the wake time by the release-gate catch-up below; the clock
    // (realFramePacer.schedule) still sees the arrival.
    auto limiterArrival = DiagnosticsClock::now();
    // Transport half of worker admission; the pacing half is decided below.
    const bool detachedOutputTransport =
        detachedOutputModeAdmits(directUnthrottled, this->currentPresentMode) &&
        DeferredPresent::supportsChain(lowerNextChain) &&
        this->info.deferredPresentQueue &&
        (queue == vk.queue() || (this->info.alternatePresentFamily &&
            this->info.deferredPresentQueue->queue == vk.queue()));
    const auto [baseFpsCap, autoCapRetune] = this->prepareSourceCap(vk, swapchain, detachedOutputTransport);
    // An automatic cap change between two automatic values must move the next
    // source boundary, not grant a free frame; a free frame deepens the GPU
    // queue by one frame and costs about 0.3 s of render-fence holds near the
    // GPU limit.
    const auto limiterDeadline = this->realFramePacer.schedule(
        limiterArrival, baseFpsCap, autoCapRetune
    );
    const bool ownedTimingControlsOutput = this->presentTiming.controlsOutput(0);
    std::optional<uint32_t> sourceRefreshHz;
#if defined(VK_EXT_present_timing) && defined(VK_KHR_present_id2)
    if (ownedTimingControlsOutput) {
        const double refresh = this->presentTiming.refreshRate(0);
        if (OrderedPresentTimeline::validRate(refresh))
            sourceRefreshHz = static_cast<uint32_t>(std::round(refresh));
    }
#endif
    // These transports already own an output clock. Preparing inside a
    // target-matched automatic cap must not add another CPU output clock.
    const bool compositorOutputTiming = ownedTimingControlsOutput;
    const bool applicationTimingOwner = hasPresentTiming(lowerNextChain);
    const bool nativeFifoOutputPacing = !compositorOutputTiming &&
        nativeFifoOutputPacingEligible(this->currentPresentMode);
    const auto capInterval = baseFpsCap > 0
        ? std::chrono::duration_cast<DiagnosticsClock::duration>(
            std::chrono::duration<double>(1.0 / baseFpsCap))
        : DiagnosticsClock::duration{};
    // The application releases its producer through its own wait for a
    // token recorded after this present (VKD3D-Proton without a present
    // ID). Apply the cap there instead of holding its queue-submission
    // thread. With a cap the release wait enforces it. Without one the
    // present still returns without joining the worker, and the release wait
    // is not delayed. The release wait holds only a deadline within three cap
    // intervals of the present. A present arriving earlier sleeps until three
    // intervals before its deadline and then counts as arriving at that wake
    // time, so every later read of limiterArrival sees the wake time. The clock
    // and the gate's deadline are unchanged, and the gate is still armed at the
    // deadline.
    const bool releaseGateHolds = this->releaseGate.active() &&
        detachedOutputTransport &&
        !this->recoveryState.orderedAcquireRecovery.active();
    if (releaseGateHolds) {
        if (const auto catchUp = releaseGateCatchUp(limiterArrival, limiterDeadline, capInterval)) {
            const auto waitStarted = DiagnosticsClock::now();
            std::this_thread::sleep_until(*catchUp);
            limiterArrival = DiagnosticsClock::now();
            if (this->pacingProfile) {
                this->pacingProfile->wait(PacingProfile::SourceCapWait, limiterArrival - waitStarted);
                this->pacingProfile->wait(PacingProfile::SourceCapWakeLateness,
                    limiterArrival - std::max(*catchUp, waitStarted));
            }
        }
    }
    const bool releaseGated = releaseGateHolds &&
        limiterDeadline - limiterArrival <= 3 * capInterval;
    // Just-in-time release (low_latency; low_latency.hpp). A capped source present sets the
    // delay of its release point from its lead after the catch-up above. The cap clock and
    // limiterDeadline do not move. The delay is zero, and every hold it adds is off, without a
    // cap or frame generation and while the application's Reflex limiter or AMD anti-lag holds the
    // game. The just-in-time batch start stays on with either (latency.justInTime).
    const bool antiLagHoldsGame = this->antiLagFrameLimit(vk.dev()).holdsGame(AntiLagFrameLimit::Clock::now());
    const bool reflex = this->reflexFrameLimit(swapchain).reflexLowLatency();
    const auto latency = lowLatencyPlan(baseFpsCap > 0,
        effectiveFrameGenerationEnabled(this->profile), reflex || antiLagHoldsGame);
    static const bool recoverReflex = environmentFlagEnabled(std::getenv("FGVK_REFLEX_BACKLOG"));
    this->reflexAttribution->backlog.enable(recoverReflex && reflex && this->reflexPresentId &&
        effectiveFrameGenerationEnabled(this->profile) && this->deferredPresent);
    // A late present's lead is negative by its lateness (lastLateness), so the controller sees how
    // late it is. The release gate and the logs below keep the plain deadline minus arrival.
    const auto releaseDelay = this->lowLatencyRelease.update(latency.releaseDelay,
        (limiterDeadline - limiterArrival) - this->realFramePacer.lastLateness(), capInterval);
    const auto releasePoint = limiterDeadline + releaseDelay;
    // True FIFO. While the worker is behind schedule for a free lower image, the release of this present and,
    // when it is not release-gated, its return wait (release_gate.hpp, TrueFifoCompletion below).
    const bool trueFifo = this->currentPresentMode == VK_PRESENT_MODE_FIFO_KHR &&
        effectiveFrameGenerationEnabled(this->profile);
    // GPU release (L5, low_latency.hpp): while the release delay runs, the next frame's release
    // point is also no earlier than the predicted GPU release, or a stepping hold without split
    // timestamps. Otherwise every token keeps its deadline.
    const auto gpuRelease = this->stepGpuRelease(latency.releaseDelay, limiterArrival, capInterval);
    // The token's hold: the GPU hold, and with true FIFO also the worker's behind flag (release_gate.hpp).
    GpuHold tokenHold = gpuRelease.hold;
    if (trueFifo && this->deferredPresent) tokenHold.fifoBehind = this->deferredPresent->behindFlag();
    // The native acquire fallback holds the application's next acquire until this point, one
    // cap interval before this present's release point (entrypoint.cpp).
    this->releaseGate.setAcquireRelease(latency.releaseDelay
        ? std::optional{releasePoint - capInterval} : std::nullopt, gpuRelease.hold);
    // Recorded before the sleeps below: a game wait for this submit may complete during them.
    if (latency.releaseDelay && lastSubmit)
        this->releaseGate.recordLastSubmit(lastSubmit->semaphore, lastSubmit->value, releasePoint,
            tokenHold);
    if (this->pacingProfile) this->pacingProfile->lowLatency(latency.justInTime, releaseDelay,
        this->releaseGate.consumedKinds() | (latency.reflexHolds ? reflexKindBit : 0u),
        latency.justInTime);
    const bool readyOutputPacing = fixedReadyOutputPacingEligible(
        this->profile, directUnthrottled || nativeFifoOutputPacing,
        compositorOutputTiming || applicationTimingOwner,
        this->recoveryState.orderedAcquireRecovery.active(),
        detachedOutputTransport);
    const auto completionWait = this->deferredPresent
        ? this->deferredPresent->takeCompletionPacingWait() : DeferredPresent::CompletionWait{};
    const auto completionDelay = completionWait.finished <= limiterArrival
        ? completionWait.waited : DiagnosticsClock::duration{};
    this->realFramePacer.recordCompletionPacingWait(completionDelay);
    this->realFramePacer.observeSource(limiterArrival, readyOutputPacing || releaseGated,
        this->configuredFixedGeneratedFrames + 1, releaseGated);
    // Log only (completion_spiral.hpp): it reads the same completion wait and learned period
    // that pacing used above and changes nothing.
    const auto spiral = this->completionSpiral.observeSource(limiterArrival, completionDelay,
        this->realFramePacer.learnedSourcePeriod());
    if (spiral.event == CompletionSpiralDetector::Event::suspected)
        std::cerr << "framegen-vulkan: completion spiral suspected: period_ms=" << spiral.periodMs
                  << " completion_wait_ms=" << spiral.meanCompletionWaitMs << " windows=" << spiral.windows
                  << " context=" << this->diagnosticsState.contextId << '\n';
    else if (spiral.event == CompletionSpiralDetector::Event::cleared)
        std::cerr << "framegen-vulkan: completion spiral cleared: period_ms=" << spiral.periodMs
                  << " context=" << this->diagnosticsState.contextId << '\n';
    const bool sourceDeadlinePreparation = !releaseGated && limiterDeadline > limiterArrival &&
        baseCapPacesOutputs(
            this->profile, baseFpsCap,
            (this->privateOrderedTransport || ownedTimingControlsOutput || directUnthrottled ||
                nativeFifoOutputPacing) &&
                !this->recoveryState.orderedAcquireRecovery.active(),
            sourceRefreshHz, directUnthrottled, nativeFifoOutputPacing,
            applicationTimingOwner) &&
        orderedGeneratedBatchCanPrepareBeforeCap(
            this->info.requestedMinImageCount, this->info.images.size(),
            generatedFrameCapacityForActivePolicy(this->profile),
            this->recoveryState.generatedImageAdmission.underPressure());
    // Bridge and owned Vulkan timing already space outputs in the compositor.
    // Prepare inside the cap interval without adding a second output clock.
    const bool sourceDeadlinePacing = sourceDeadlinePreparation &&
        !compositorOutputTiming;
    if (sourceDeadlinePreparation && compositorOutputTiming)
        this->outputSourceDeadline = limiterDeadline;
    if (!sourceDeadlinePacing && !readyOutputPacing && !releaseGated)
        this->realFramePacer.resetOutputs();
    // The application's own present ID, when its chain attached one. Such a present
    // is released through that ID instead of the next submit (see ReleaseArm).
    std::optional<uint64_t> applicationPresentId;
#if defined(VK_KHR_present_id2)
    applicationPresentId = applicationIds.id;
#endif
    // With the release delay on, an ID on an immediate or mailbox present is not one the
    // application waits on (DXVK attaches an ID to every present but waits on it only in FIFO
    // modes). It would only fill the gate's backlog, so the present is released through its
    // submit like a present without an ID.
    if (latency.releaseDelay && (this->currentPresentMode == VK_PRESENT_MODE_IMMEDIATE_KHR ||
            this->currentPresentMode == VK_PRESENT_MODE_MAILBOX_KHR))
        applicationPresentId.reset();
    // Destroyed after the return-deadline sleep below. Arm on every capped
    // return, including holds, so the release wait can be observed first. An
    // uncapped detached return arms at its arrival: that deadline never delays
    // the release wait, and arming lets the gate see the producer's token wait.
    // A present with an application ID records that ID as its token instead: the
    // application's wait for the ID is then the release wait, and no submit is armed.
    ReleaseArm releaseArm{this->releaseGate, queue, swapchain,
        baseFpsCap > 0 ? std::optional{releasePoint}
            : detachedOutputTransport ? std::optional{limiterArrival}
            : std::nullopt,
        applicationPresentId, tokenHold};
    if (!releaseGated && !sourceDeadlinePreparation && limiterDeadline > limiterArrival) {
        const auto waitStarted = this->pacingProfile ? DiagnosticsClock::now() : DiagnosticsClock::time_point{};
        std::this_thread::sleep_until(limiterDeadline);
        if (this->pacingProfile) {
            const auto finished = DiagnosticsClock::now();
            this->pacingProfile->wait(PacingProfile::SourceCapWait, finished - waitStarted);
            this->pacingProfile->wait(PacingProfile::SourceCapWakeLateness,
                finished - std::max(limiterDeadline, waitStarted));
            this->pacingProfile->wait(PacingProfile::SourceDeadlineLateness,
                std::max(DiagnosticsClock::duration{}, finished - limiterDeadline));
        }
    }
    // Declared before SourceCapCompletion, so it runs after the source-cap sleep. A present that is not
    // release-gated waits here while the worker is behind schedule (bounded by maxDelay). Every present also reports
    // the FIFO hold that the application's waits spent since the previous present.
    TrueFifoCompletion trueFifoCompletion{this->releaseGate, this->pacingProfile.get(),
        trueFifo && this->deferredPresent && !releaseGated
            ? ReleaseGate::Release{.consumed = true, .fifoBehind = this->deferredPresent->behindFlag()}
            : ReleaseGate::Release{}};

    // Output deadlines may put the last image before the cap boundary. Keep
    // the existing application-return deadline on every exit, including
    // fallback and exception paths, without adding another frame of latency.
    SourceCapCompletion sourceCapCompletion{sourceDeadlinePreparation
        ? std::optional{limiterDeadline} : std::nullopt, this->pacingProfile.get()};

    const auto presentNow = DiagnosticsClock::now();
    // Observe the reserved real-frame cadence, while resource/recovery clocks
    // continue using wall time. Capped work uses the existing limiter's
    // slack; control returns to the game no earlier than that same deadline.
    const auto cadenceNow = sourceDeadlinePreparation
        ? std::max(limiterDeadline, presentNow) : presentNow;
    PresentInvocation invocation{
        .vk = vk,
        .queue = queue,
        .swapchain = swapchain,
        .nextChain = lowerNextChain,
        .imageIndex = imageIndex,
        .waitSemaphores = waitSemaphores,
        .cadenceStarted = cadenceNow,
        .started = startPhaseTimer(),
        .limiterArrival = limiterArrival,
        .originalPresentDeadline = sourceDeadlinePacing
            ? std::optional{limiterDeadline} : std::nullopt,
        .deferredOutputEligible = (readyOutputPacing || releaseGated ||
            sourceDeadlinePacing) && detachedOutputTransport,
        .profiler = this->pacingProfile.get(),
    };
    OutputWaitObservation outputWaitObservation{this->realFramePacer, invocation, this->pacingProfile.get(),
        this->deferredOutputQueuedThisFrame};

    const OutputPacing pacing{
        .limiterDeadline = limiterDeadline,
        .capInterval = capInterval,
        .baseFpsCap = baseFpsCap,
        .sourceDeadlinePacing = sourceDeadlinePacing,
        .readyOutputPacing = readyOutputPacing,
        .releaseGated = releaseGated,
        .justInTime = latency.justInTime,
    };
    return this->deliverFrame(invocation, presentNow, pacing);
}

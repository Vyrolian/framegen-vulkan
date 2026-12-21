/* SPDX-License-Identifier: GPL-3.0-or-later */

#include "context_impl.hpp"
#include <cmath>
#include <atomic>
#include <iostream>
#include <exception>
#include <string_view>

using namespace fgvk;
using namespace fgvk::backend;

namespace {
    // Diagnostic split samples retained for the render layer; the oldest is dropped first.
    constexpr size_t splitQueueCapacity = 8;

    /// The calibrated-timestamp entry point, but only when the backend device can
    /// pair its timestamp counter with CLOCK_MONOTONIC. Null means unavailable.
    PFN_vkGetCalibratedTimestampsKHR splitCalibrationFunction(const vk::Vulkan& vulkan) {
        const char* extension = vulkan.calibratedTimestampsExtension();
        const auto queryDomains = vulkan.fi().GetPhysicalDeviceCalibrateableTimeDomainsKHR;
        if (!extension || !queryDomains)
            return nullptr;
        uint32_t count{};
        if (queryDomains(vulkan.physdev(), &count, nullptr) != VK_SUCCESS || count == 0)
            return nullptr;
        std::vector<VkTimeDomainKHR> domains(count);
        if (queryDomains(vulkan.physdev(), &count, domains.data()) != VK_SUCCESS)
            return nullptr;
        const auto offered = [&domains](const VkTimeDomainKHR domain) {
            return std::ranges::find(domains, domain) != domains.end();
        };
        if (!offered(VK_TIME_DOMAIN_DEVICE_KHR) || !offered(VK_TIME_DOMAIN_CLOCK_MONOTONIC_KHR))
            return nullptr;
        const bool khr = std::string_view(extension) == VK_KHR_CALIBRATED_TIMESTAMPS_EXTENSION_NAME;
        return reinterpret_cast<PFN_vkGetCalibratedTimestampsKHR>(vulkan.fi().GetDeviceProcAddr(
            vulkan.dev(), khr ? "vkGetCalibratedTimestampsKHR" : "vkGetCalibratedTimestampsEXT"));
    }

    /// Diagnostic only: one line per process, for the first split step that could not start.
    void reportSplitUnavailable(const std::string_view reason, const std::string_view detail = {}) {
        static std::atomic<bool> reported{false};
        if (reported.exchange(true))
            return;
        std::cerr << "framegen-vulkan: GPU split profile unavailable; reason=" << reason;
        if (!detail.empty())
            std::cerr << "; " << detail;
        std::cerr << '\n';
    }

    /// Diagnostic only: one line per process, for the first pass-step read that failed.
    void reportPassStepUnavailable(const std::string_view detail) {
        static std::atomic<bool> reported{false};
        if (reported.exchange(true))
            return;
        std::cerr << "framegen-vulkan: GPU pass-step profile unavailable; reason=queries; " << detail << '\n';
    }

    // Generated batches per pass-step summary; the render layer consumes each summary once.
    constexpr size_t passWindowBatches = 240;
    constexpr size_t passSummaryCapacity = 512;

    /// Nearest-rank percentile of an ascending sample list, in nanoseconds.
    int64_t nearestRankNs(const std::vector<int64_t>& sorted, const size_t percent) {
        if (sorted.empty())
            return 0;
        const size_t rank = (percent * sorted.size() + 99) / 100;
        return sorted.at(std::clamp<size_t>(rank, 1, sorted.size()) - 1);
    }
}

void Instance::enableFrameProfiling(Context& context, const bool collectCompleted) { // NOLINT (static)
    context.enableFrameProfiling(collectCompleted);
}

std::optional<FrameProfile> Instance::takeCompletedFrameProfile(Context& context) { // NOLINT (static)
    return context.takeCompletedFrameProfile();
}

FrameProfile Instance::readFrameProfile(const Context& context) const { // NOLINT (static)
    return context.readFrameProfile();
}

void Instance::enableSplitProfile(Context& context, bool retainCompleted) { // NOLINT (static)
    context.enableSplitProfile(retainCompleted);
}

std::vector<SplitFrameProfile> Instance::takeCompletedSplitProfiles(Context& context) { // NOLINT (static)
    return context.takeCompletedSplitProfiles();
}

void Instance::enablePassStepProfile(Context& context) { // NOLINT (static)
    context.enablePassStepProfile();
}

std::vector<PassStepSummary> Instance::takePassStepSummaries(Context& context) { // NOLINT (static)
    return context.takePassStepSummaries();
}

bool Instance::splitProfileEnabled(const Context& context) const { // NOLINT (static)
    return context.splitProfileEnabled();
}

std::optional<CompletedBatchEnd> Instance::latestBatchEnd(const Context& context) const { // NOLINT (static)
    return context.latestBatchEnd();
}

std::optional<OpticalFlowMotion> Instance::opticalFlowMotion(const Context& context) const { // NOLINT (static)
    return context.opticalFlowMotion();
}

std::optional<bool> Instance::previousBatchPending(const Context& context) const { // NOLINT (static)
    return context.previousBatchPending();
}

void Instance::pollSplitProfiles(Context& context) { // NOLINT (static)
    context.pollSplitProfiles();
}

void Context::enableSplitProfile(const bool retainCompleted) {
    if (this->fidx != 0 || this->hasScheduledWork() || this->split)
        throw backend::error("Split profiling requires a fresh unscheduled context");
    const auto& vulkan = this->ctx.vk.get();
    const auto calibrate = splitCalibrationFunction(vulkan);
    if (!calibrate) {
        reportSplitUnavailable("calibration");
        return;
    }
    try {
        auto state = std::make_unique<SplitProfilingState>();
        state->retainCompleted = retainCompleted;
        for (auto& pool : state->pools)
            pool.emplace(vulkan, 4);
        const auto& first = *state->pools.front();
        state->clock = vk::CalibratedClock(vulkan.dev(), calibrate,
            first.timestampValidBits(), first.timestampPeriodNanoseconds());
        if (!state->clock.recalibrate()) {
            reportSplitUnavailable("calibration");
            return;
        }
        state->calibratedAt = ProfileClock::now();
        this->split = std::move(state);
    } catch (const std::exception& error) {
        reportSplitUnavailable("queries", error.what());
    }
}

std::vector<SplitFrameProfile> Context::takeCompletedSplitProfiles() {
    if (!this->split)
        return {};
    std::vector<SplitFrameProfile> profiles(this->split->completed.begin(), this->split->completed.end());
    this->split->completed.clear();
    return profiles;
}

void Context::enablePassStepProfile() {
    if (this->fidx != 0 || this->hasScheduledWork() || this->passSteps)
        throw backend::error("Pass-step profiling requires a fresh unscheduled context");
    // Without split boundaries there is no fence-ordered reader; the split path has reported why.
    if (!this->split || this->split->failed)
        return;
    const auto& vulkan = this->ctx.vk.get();
    auto state = std::make_unique<PassStepProfilingState>();
    for (auto& pool : state->pools)
        pool.emplace(vulkan, PassStepProfilingState::queryCount);
    this->passSteps = std::move(state);
}

std::vector<PassStepSummary> Context::takePassStepSummaries() {
    if (!this->passSteps)
        return {};
    auto summaries = std::move(this->passSteps->completed);
    this->passSteps->completed.clear();
    return summaries;
}

void Context::collectPassSteps(const size_t phase) {
    auto& state = *this->passSteps;
    if (state.failed)
        return;
    const auto& names = state.names.at(phase);
    const size_t stepCount = names.prepass.size() + names.generated.size();
    if (stepCount == 0)
        return;
    const auto& pool = *state.pools.at(phase);
    std::array<uint64_t, PassStepProfilingState::queryCount> ticks{};
    try {
        // The batch fence has signalled, so every query it wrote is available. A query that is not ready is no sample.
        if (!pool.tryReadTimestamps(std::span{ticks}.first(stepCount + 1)))
            return;
        if (state.stepNames.empty()) {
            state.stepNames = names.prepass;
            state.stepNames.insert(state.stepNames.end(), names.generated.begin(), names.generated.end());
            state.samples.assign(stepCount, {});
            for (auto& samples : state.samples)
                samples.reserve(passWindowBatches);
        } else if (state.stepNames.size() != stepCount) {
            return;
        }
        for (size_t step = 0; step < stepCount; ++step) {
            const double microseconds = pool.elapsedMicroseconds(ticks.at(step), ticks.at(step + 1));
            state.samples.at(step).push_back(static_cast<int64_t>(std::llround(microseconds * 1000.0)));
        }
        if (++state.batches < passWindowBatches)
            return;
        for (size_t step = 0; step < state.samples.size(); ++step) {
            auto& samples = state.samples.at(step);
            std::ranges::sort(samples);
            state.completed.push_back(PassStepSummary{
                .name = state.stepNames.at(step),
                .step = static_cast<uint32_t>(step),
                .batches = samples.size(),
                .p50Ns = nearestRankNs(samples, 50),
                .p95Ns = nearestRankNs(samples, 95),
            });
            samples.clear();
        }
        state.batches = 0;
        if (state.completed.size() > passSummaryCapacity)
            state.completed.erase(state.completed.begin(),
                state.completed.begin() + static_cast<std::ptrdiff_t>(state.completed.size() - passSummaryCapacity));
    } catch (const std::exception& error) {
        state.failed = true;
        reportPassStepUnavailable(error.what());
    }
}

void Context::recordSplitBatch(const bool generated) {
    if (!this->split)
        return;
    this->splitBatches.at(this->fidx % inFlightDepth) = SplitBatch{
        .frame = static_cast<uint64_t>(this->fidx),
        .phase = this->fidx % commandPhaseCount,
        .generated = generated,
        .valid = true,
    };
}

void Context::collectSplitProfiles(const std::array<bool, inFlightDepth>& signalled) {
    auto& state = *this->split;
    if (state.failed)
        return;

    // Refresh the device/host pair at most once per second. A failed call keeps the previous pair.
    const auto now = ProfileClock::now();
    if (now - state.calibratedAt >= std::chrono::seconds(1)) {
        state.calibratedAt = now;
        static_cast<void>(state.clock.recalibrate());
    }
    for (size_t slot = 0; slot < inFlightDepth; ++slot) {
        auto& batch = this->splitBatches.at(slot);
        // Only a slot whose fence this prepareWork observed signalled is read.
        if (!signalled.at(slot) || !batch.valid)
            continue;
        batch.valid = false;
        if (this->passSteps && batch.generated)
            this->collectPassSteps(batch.phase);
        try {
            std::array<uint64_t, 4> ticks{};
            if (!state.pools.at(batch.phase)->tryReadTimestamps(ticks))
                continue;
            const auto batchEndNs = state.clock.monotonicNanoseconds(ticks[3]);
            // Slots are read in slot order, not batch order: keep the newest batch. Zero means uncalibrated.
            if (batchEndNs > 0 && (!state.latest || batch.frame > state.latest->backendFrameIndex))
                state.latest = CompletedBatchEnd{.backendFrameIndex = batch.frame, .batchEndNs = batchEndNs};
            if (!batch.generated || !state.retainCompleted)
                continue;
            state.completed.push_back(SplitFrameProfile{
                .backendFrameIndex = batch.frame,
                .fgStartNs = state.clock.monotonicNanoseconds(ticks[0]),
                .prepassEndNs = state.clock.monotonicNanoseconds(ticks[1]),
                .generatedEndNs = state.clock.monotonicNanoseconds(ticks[2]),
                .batchEndNs = batchEndNs,
            });
            if (state.completed.size() > splitQueueCapacity)
                state.completed.pop_front();
        } catch (const std::exception& error) {
            state.failed = true;
            reportSplitUnavailable("queries", error.what());
            return;
        }
    }
}

void Context::enableFrameProfiling(const bool collectCompleted) {
    if (this->fidx != 0 || this->hasScheduledWork() || this->profiling)
        throw backend::error("Frame profiling requires a fresh unscheduled context");
    this->profiling = std::make_unique<FrameProfilingState>(this->ctx.vk, this->capacity, collectCompleted);
}

std::optional<FrameProfile> Context::takeCompletedFrameProfile() {
    return this->profiling ? this->profiling->completed.take() : std::nullopt;
}

FrameProfile Context::readFrameProfile() const {
    if (!this->profiling || !this->hasScheduledWork() || this->profiling->generatedCount == 0)
        throw backend::error("No generated batch is available for frame profiling");
    const auto& state = *this->profiling;
    const auto ticks = state.queries.timestamps(static_cast<uint32_t>(4 + state.generatedCount * 3));
    auto result = state.timings;
    result.backendFrameIndex = this->fidx - 1;
    result.gpuPrepassUs = state.queries.elapsedMicroseconds(ticks.at(0), ticks.at(2));
    result.gpuInputConversionUs = this->sourceColorConversion
        ? state.queries.elapsedMicroseconds(ticks.at(0), ticks.at(1)) : 0.0;
    result.gpuMotionEstimationUs = state.queries.elapsedMicroseconds(
        ticks.at(this->sourceColorConversion ? 1 : 0), ticks.at(2));
    result.gpuGeneratedUs.reserve(state.generatedCount);
    result.gpuSynthesisUs.reserve(state.generatedCount);
    result.gpuOutputConversionUs.reserve(state.generatedCount);
    for (size_t i = 0; i < state.generatedCount; ++i) {
        const size_t begin = 4 + i * 3;
        result.gpuGeneratedUs.push_back(state.queries.elapsedMicroseconds(ticks.at(begin), ticks.at(begin + 2)));
        result.gpuSynthesisUs.push_back(state.queries.elapsedMicroseconds(
            ticks.at(begin), ticks.at(begin + (this->destColorConversion ? 1 : 2))));
        result.gpuOutputConversionUs.push_back(this->destColorConversion
            ? state.queries.elapsedMicroseconds(ticks.at(begin + 1), ticks.at(begin + 2)) : 0.0);
    }
    result.gpuSpanUs = state.queries.elapsedMicroseconds(ticks.front(), ticks.at(3));
    result.timestampValidBits = state.queries.timestampValidBits();
    result.timestampPeriodNs = state.queries.timestampPeriodNanoseconds();
    return result;
}

void Context::pollSplitProfiles() {
    if (!this->split || this->split->failed)
        return;
    // prepareWork observes only the slot it reuses (three batches back). One non-blocking
    // status query per scheduled slot finds newer completed batches; nothing waits.
    std::array<bool, inFlightDepth> signalled{};
    for (size_t slot = 0; slot < inFlightDepth; ++slot)
        signalled.at(slot) = this->fenceScheduled.at(slot) && this->splitBatches.at(slot).valid
            && this->cmdbufFences.at(slot).signalled(this->ctx.vk);
    this->collectSplitProfiles(signalled);
}

std::optional<bool> Context::previousBatchPending() const {
    // Every scheduled batch increments fidx, so the last one owns the slot before it.
    if (this->fidx == 0) return std::nullopt;
    const size_t slot = (this->fidx - 1) % inFlightDepth;
    // A slot prepareWork already observed complete is no longer scheduled.
    if (!this->fenceScheduled.at(slot)) return false;
    return !this->cmdbufFences.at(slot).signalled(this->ctx.vk);
}

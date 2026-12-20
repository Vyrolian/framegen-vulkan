/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "swapchain/deferred_present.hpp"

namespace fgvk::layer {

// The worker lives on its thread's stack. Only the worker touches its phase history,
// timing targets and pending mode. The shared batch ring stays on the owner.
struct DeferredPresent::Worker {
    DeferredPresent& owner;
    std::unique_lock<std::mutex> lock;

    explicit Worker(DeferredPresent& owner) : owner(owner), lock(owner.mutex) {}

#if defined(VK_EXT_present_timing)
    // PT1 rule 1: a relative application target. An absolute or a zero target is forwarded as the application wrote it.
    [[nodiscard]] static bool relativeRequest(const VkPresentTimingInfoEXT& timing) noexcept {
        return timing.targetTime != 0 &&
            (timing.flags & VK_PRESENT_TIMING_INFO_PRESENT_AT_RELATIVE_TIME_BIT_EXT) != 0;
    }
    // Floor(target * numerator / denominator) in integer ns, exact for any target. The numerator is at most the
    // denominator, so the product never overflows.
    [[nodiscard]] static uint64_t relativeShare(const uint64_t target, const uint64_t numerator,
            const uint64_t denominator) noexcept {
        return target / denominator * numerator + target % denominator * numerator / denominator;
    }
    // PT1, worker thread only: the relative target of the most recent real this worker presented with one, and the fields a
    // generated output of a later batch copies from it (rule 3). Forgotten by rules 4 and the 250 ms reset of run().
    struct RelativeTiming {
        bool valid{};
        VkSwapchainKHR swapchain{};
        VkPresentTimingInfoFlagsEXT flags{};
        uint64_t targetTime{};
        uint64_t timeDomainId{};
        VkPresentStageFlagsEXT stage{};
    };
    // PT2 rule 1: an absolute application target, a nonzero target without the relative flag.
    [[nodiscard]] static bool absoluteRequest(const VkPresentTimingInfoEXT& timing) noexcept {
        return timing.targetTime != 0 && (timing.flags & VK_PRESENT_TIMING_INFO_PRESENT_AT_RELATIVE_TIME_BIT_EXT) == 0;
    }
    // PT2 rule 3: the largest interval between two absolute targets that generated outputs share. A wider pair is not a
    // frame cadence (the application paused or changed its target), so it gives no share.
    static constexpr uint64_t absoluteIntervalLimitNs = 250'000'000;
    // PT2, worker thread only: the last two absolute reals this worker presented on one swapchain (rule 2), and the fields a
    // generated output of a later batch copies from the newer one (rule 3). A real switches which state is live (rule 4).
    struct AbsoluteTiming {
        bool valid{};
        bool haveOlder{};
        VkSwapchainKHR swapchain{};
        uint64_t olderTargetTime{};
        uint64_t newerTargetTime{};
        VkPresentTimingInfoFlagsEXT flags{};
        uint64_t timeDomainId{};
        VkPresentStageFlagsEXT stage{};
    };
    // PT2 rule 2: the newer target minus the older one, when both exist, the newer is later, and the pair is within the limit.
    [[nodiscard]] static bool absoluteInterval(const AbsoluteTiming& state, uint64_t& interval) noexcept {
        if (!state.valid || !state.haveOlder || state.newerTargetTime <= state.olderTargetTime) return false;
        interval = state.newerTargetTime - state.olderTargetTime;
        return interval <= absoluteIntervalLimitNs;
    }
    // PT2 rules 2 and 4: a presented absolute real joins the pair. Another timeDomainId (or another swapchain) starts a new
    // pair with this real alone, so no interval is ever taken across domains. The RELATIVE flag is never copied.
    static void recordAbsolute(AbsoluteTiming& state, const VkPresentTimingInfoEXT& timing,
            const VkSwapchainKHR swapchain) noexcept {
        if (!state.valid || state.swapchain != swapchain || state.timeDomainId != timing.timeDomainId) {
            state = AbsoluteTiming{};
            state.valid = true;
            state.swapchain = swapchain;
            state.timeDomainId = timing.timeDomainId;
        } else {
            state.olderTargetTime = state.newerTargetTime;
            state.haveOlder = true;
        }
        state.newerTargetTime = timing.targetTime;
        state.flags = static_cast<VkPresentTimingInfoFlagsEXT>(timing.flags &
            ~static_cast<VkPresentTimingInfoFlagsEXT>(VK_PRESENT_TIMING_INFO_PRESENT_AT_RELATIVE_TIME_BIT_EXT));
        state.stage = timing.targetTimeDomainPresentStage;
    }
#endif
#if defined(VK_EXT_present_timing)
    // These values are written to the output trace.
    enum class TimingKind : uint8_t {
        None = 0, Application = 1, RelativeReal = 2, RelativeGenerated = 3, AbsoluteGenerated = 4,
    };
    struct OutputTiming {
        VkPresentTimingInfoEXT info{};
        TimingKind kind{TimingKind::None};
        uint64_t absoluteLeadNs{};
    };

    // PT1 and PT2: split application targets across a batch using a local copy of the timing metadata.
    static OutputTiming timingForOutput(const Job& job, const Batch& batch, const RelativeTiming& relativeTiming,
            const AbsoluteTiming& absoluteTiming) {
        const auto& metadata = job.metadata;
        const size_t limit = batch.limit;
        const size_t index = batch.consumed;
        OutputTiming timing{
            .info = metadata.timing,
            .kind = metadata.hasTiming ? TimingKind::Application : TimingKind::None,
        };
        if (limit <= 1) return timing;
        if (job.generated && !metadata.hasTiming) {
            uint64_t interval{};
            if (relativeTiming.valid) {
                // Inherit one share of the remembered relative target, without reserving feedback.
                timing.info = VkPresentTimingInfoEXT{
                    .sType = VK_STRUCTURE_TYPE_PRESENT_TIMING_INFO_EXT,
                    .flags = relativeTiming.flags,
                    .targetTime = relativeTiming.targetTime / limit,
                    .timeDomainId = relativeTiming.timeDomainId,
                    .presentStageQueries = 0,
                    .targetTimeDomainPresentStage = relativeTiming.stage,
                };
                timing.kind = TimingKind::RelativeGenerated;
            } else if (absoluteInterval(absoluteTiming, interval)) {
                // Count every earlier generated output, including skips, to place this absolute share.
                size_t before{};
                for (size_t i = 0; i < index; ++i)
                    before += batch.aggregate.calls[i].generated ? 1 : 0;
                const uint64_t place = std::min<uint64_t>(before + 1, limit - 1);
                const uint64_t offset = relativeShare(interval, place, limit);
                timing.info = VkPresentTimingInfoEXT{
                    .sType = VK_STRUCTURE_TYPE_PRESENT_TIMING_INFO_EXT,
                    .flags = absoluteTiming.flags,
                    .targetTime = absoluteTiming.newerTargetTime + offset,
                    .timeDomainId = absoluteTiming.timeDomainId,
                    .presentStageQueries = 0,
                    .targetTimeDomainPresentStage = absoluteTiming.stage,
                };
                timing.kind = TimingKind::AbsoluteGenerated;
                timing.absoluteLeadNs = offset;
            }
        } else if (!job.generated && metadata.hasTiming && relativeRequest(metadata.timing)) {
            // The real takes the relative target less the shares of the generated outputs that presented.
            size_t presented{};
            for (size_t i = 0; i < index; ++i)
                presented += batch.aggregate.calls[i].generated && !batch.aggregate.calls[i].skipped ? 1 : 0;
            timing.info.targetTime = relativeShare(metadata.timing.targetTime,
                limit - std::min(presented, limit - 1), limit);
            timing.kind = TimingKind::RelativeReal;
        }
        return timing;
    }

    void recordOutputTimingLocked(const Job& job, const Completion& result, const OutputTiming& timing,
            RelativeTiming& relativeTiming, AbsoluteTiming& absoluteTiming) {
        if (job.generated) {
            if (result.skipped) return;
            if (timing.kind == TimingKind::RelativeGenerated) {
                owner.timingRelativeGenerated.fetch_add(1, std::memory_order_relaxed);
                owner.timingRelativeGeneratedLastNs.store(timing.info.targetTime, std::memory_order_relaxed);
            } else if (timing.kind == TimingKind::AbsoluteGenerated) {
                owner.timingAbsoluteGenerated.fetch_add(1, std::memory_order_relaxed);
                owner.timingAbsoluteGeneratedLeadNs.store(timing.absoluteLeadNs, std::memory_order_relaxed);
            }
            return;
        }

        if (timing.kind == TimingKind::RelativeReal && !result.skipped) {
            owner.timingRelativeReal.fetch_add(1, std::memory_order_relaxed);
            owner.timingRelativeRealLastNs.store(timing.info.targetTime, std::memory_order_relaxed);
        }
        const auto& metadata = job.metadata;
        // PT1 and PT2: a presented real remembers its own target. A skipped real with
        // a target of that kind keeps the corresponding history. Other reals clear it.
        const bool relative = metadata.hasTiming && relativeRequest(metadata.timing);
        const bool absolute = metadata.hasTiming && absoluteRequest(metadata.timing);
        if (!relative) {
            relativeTiming = {};
        } else if (!result.skipped) {
            relativeTiming = RelativeTiming{
                .valid = true, .swapchain = job.swapchain, .flags = metadata.timing.flags,
                .targetTime = metadata.timing.targetTime, .timeDomainId = metadata.timing.timeDomainId,
                .stage = metadata.timing.targetTimeDomainPresentStage,
            };
        }
        if (!absolute) {
            absoluteTiming = {};
        } else if (!result.skipped) {
            recordAbsolute(absoluteTiming, metadata.timing, job.swapchain);
        }
        if (metadata.hasTiming && !result.skipped) {
            if (metadata.timing.targetTime == 0) owner.timingAppZero.fetch_add(1, std::memory_order_relaxed);
            else if (relative) owner.timingAppRelative.fetch_add(1, std::memory_order_relaxed);
            else owner.timingAppAbsolute.fetch_add(1, std::memory_order_relaxed);
        }
    }
#endif

    Clock::duration readinessShift{};
    Clock::time_point readyAt{};
    Clock::duration slack{};
    // A held batch's start minus readyAt (diagnostics only).
    Clock::duration batchPhaseHold{};
    // The first output's readiness block took the phase-locked hold.
    bool batchHeld{};
    // Readiness shift shared by the batch. An early hold-off batch can shorten its
    // generated intervals to spread the timing without shifting the real slot.
    Clock::duration batchShift{};
    Clock::duration slotCompression{};
    bool readinessMiss{};
    bool staleBatch{};
    VkSemaphore missingContinuation{};
    // A replaced real can be the only carrier of a persistent mode switch.
    // Keep it through further skips until this swapchain actually presents.
    VkSwapchainKHR pendingModeSwapchain{};
    VkPresentModeKHR pendingMode{};
    ReadinessWait readinessWait;
    Clock::duration workerWait{};
    // Last output of the previous batch on this worker, for cross-batch spacing.
    Clock::time_point previousStarted{}, previousFinished{}, previousScheduled{};
    bool havePrevious{};
    VkSwapchainKHR previousRealSwapchain{};
    int64_t priorRealSlot{}, priorRealMarker{};
    uint32_t heldLowerImages{};
    Clock::time_point lastBatchFinished{};
#if defined(VK_EXT_present_timing)
    // PT1 rule 4: the relative target a later batch's generated outputs share (worker thread only).
    RelativeTiming relativeTiming{};
    // The last two absolute reals, whose interval the next batch's generated outputs share (worker thread only).
    AbsoluteTiming absoluteTiming{};
#endif

    // One output owns its snapshot while the producer can append to the batch.
    // The head cannot retire until this output is published under the batch lock.
    struct Output {
        size_t index;
        Job current;
        bool first;
        Readiness ready;
        size_t limit;
        bool copyTail{};
        Clock::time_point deadline{};
        Clock::time_point unmovedDeadline{};
        bool meteringNoWait{};
        bool leadOutput{};
        Clock::duration appliedLead{};
        InternalPreparation prep{};
        bool earlyGenerated{};
        bool mailboxSkip{};
        bool abortOutput{};
        Clock::time_point scheduledDeadline{};
        Clock::time_point giveUpAt{Clock::time_point::max()};
        uint32_t copyPhaseNs{};
        bool timedCommit{};
#if defined(VK_EXT_present_timing)
        OutputTiming timing{};
#endif
    };

    bool hasOutputLocked() const {
        return owner.count && owner.batches[owner.head].consumed < owner.batches[owner.head].produced;
    }

    void run() {
        for (;;) {
            // The worker waits for a job, so nothing is behind schedule until the next job's lower image is due.
            // Clear only when the wait below blocks. With a job pending the flag keeps the state that
            // updateQueuedLocked gave it, so a queued backlog still holds the game through the next output.
            if (!hasOutputLocked()) owner.behind->set(false);
            owner.changed.wait(lock, [this] {
                return owner.stopping || hasOutputLocked();
            });
            if (owner.stopping) {
                owner.behind->set(false);
                return;
            }
            Batch& batch = owner.batches[owner.head];
            const size_t index = batch.consumed;
            Output out{index, batch.jobs[index], index == 0, batch.readiness, batch.limit};
            scheduleLocked(batch, out);

            lock.unlock();
            prepareOutput(batch, out);
            auto job = out.current;
            Completion result;
            submitOutput(batch, out, job, result);
            finishDelivery(out, job, result);

            lock.lock();
            publishLocked(batch, out, result);
        }
    }

    void scheduleLocked(const Batch& batch, Output& out) {
        const auto& current = out.current;
        const auto& ready = out.ready;
        const auto index = out.index;
        const auto first = out.first;
        const auto limit = out.limit;
        if (first && (lastBatchFinished != Clock::time_point{} &&
                Clock::now() - lastBatchFinished > std::chrono::milliseconds{250})) {
            owner.batchPhase.reset();
            owner.realPresentLead.forget();
#if defined(VK_EXT_present_timing)
            relativeTiming = {};
            absoluteTiming = {};
#endif
        }
#if defined(VK_EXT_present_timing)
        // Timing history belongs to a single swapchain.
        if (relativeTiming.valid && relativeTiming.swapchain != current.swapchain) relativeTiming = {};
        if (absoluteTiming.valid && absoluteTiming.swapchain != current.swapchain) absoluteTiming = {};
#endif
        if (first) owner.updateRealLead();
        if (first && ready.copyPhase == CopyPhase::Marker) {
            priorRealSlot = previousRealSwapchain == current.swapchain ? steadyNanoseconds(previousScheduled) : 0;
            priorRealMarker = 0;
        }
        out.copyTail = index > 0 &&
            (batch.jobs[index - 1].copyActive || batch.jobs[index - 1].directGenerated) &&
            !batch.aggregate.calls[index - 1].skipped;
        out.deadline = current.deadline;
        if (!first && slotCompression > Clock::duration::zero()) {
            out.deadline = std::max(current.deadline + batchShift +
                    slotCompression * static_cast<int64_t>(limit - 1 - index),
                batch.aggregate.calls[index - 1].unmovedStart() + ready.outputInterval / 4);
        } else if (!first) {
            out.deadline = nextOutputDeadline(current.deadline + batchShift,
                batch.jobs[index - 1].deadline + batchShift,
                batch.aggregate.calls[index - 1].unmovedStart());
        }
        // A just-in-time batch does not chain from the previous batch's planned phase (see the readiness below).
        if (first && havePrevious && ready.overlap && !ready.justInTime &&
                ready.outputInterval > Clock::duration::zero() &&
                Clock::now() - previousFinished < ready.outputInterval)
            out.deadline = std::max(out.deadline, previousScheduled + ready.outputInterval -
                ready.outputInterval / 16);
        // The previous output's start in unmoved time: its own correction is taken back.
        const auto unmovedGeneratedStart = out.copyTail
            ? batch.aggregate.calls[index - 1].unmovedStart()
            : Clock::time_point{};
        if (out.copyTail) {
            // The real after a generated output keeps its absolute slot (ES1: the previous output's unmoved
            // scheduled deadline plus the output interval, see copyTailFloor), but a release limit
            // may pull it in: no later than latestOutput, and at least a quarter output
            // interval after the generated present started. Generated outputs may start
            // up to a quarter output interval before the batch limit. FIFO still shows
            // each image at least one refresh.
            const auto previousUnmovedScheduled = batch.aggregate.calls[index - 1].scheduled -
                batch.aggregate.calls[index - 1].offset;
            if (slotCompression == Clock::duration::zero())
                out.deadline = std::max(out.deadline, copyTailFloor(previousUnmovedScheduled, unmovedGeneratedStart,
                    ready.outputInterval));
            const auto limitTail = [&](const Clock::time_point at) {
                return ready.latestOutput == Clock::time_point::max() ? at
                    : std::min(at, std::max(ready.latestOutput, unmovedGeneratedStart + ready.outputInterval / 4));
            };
            out.deadline = limitTail(out.deadline);
        } else {
            out.deadline = std::min(out.deadline, ready.latestOutput);
        }
        // A real after a mailbox-skipped output takes the freed slot (the skipped output's unmoved slot), when earlier.
        if (!current.generated && batch.mailboxSlot != Clock::time_point::max())
            out.deadline = std::min(out.deadline, batch.mailboxSlot);
        out.unmovedDeadline = out.deadline;
        // A real after a generated output of its batch presents earlier by the measured lead, but never before
        // the generated output's unmoved start plus a quarter interval. limitTail already keeps the unmoved deadline at
        // or after that floor, so the applied offset is zero or negative. It is kept with the call (see below). A real
        // without a lead is unchanged.
        // Only a successful metered G on this swapchain can release its own real immediately.
        // A skipped G, a fallback real or a caller's timing request keeps normal scheduling.
        out.meteringNoWait = out.copyTail && index == 1 && limit == 2 && !current.generated &&
            current.internalActive && !owner.realLeadOn && ready.copyPhase == CopyPhase::Off && !current.metadata.hasMetering &&
#if defined(VK_EXT_present_timing)
            !(current.metadata.hasTiming && current.metadata.timing.targetTime) &&
#endif
            batch.jobs[0].copy.metering == GeneratedCopy::Metering::DriverPaced &&
            batch.aggregate.calls[0].swapchain == current.swapchain &&
            batch.aggregate.calls[0].meteringFrames == 2 && batch.aggregate.calls[0].result >= VK_SUCCESS;
        out.leadOutput = owner.realLeadOn && out.copyTail && !current.generated;
        if (out.meteringNoWait) {
            out.deadline = unmovedGeneratedStart;
        } else if (out.leadOutput) {
            out.deadline = std::max(out.unmovedDeadline - owner.realPresentLead.lead,
                unmovedGeneratedStart + ready.outputInterval / 4);
            out.appliedLead = out.deadline - out.unmovedDeadline;
        }
    }

    void prepareCopy(Output& out) {
        const auto& current = out.current;
        const auto& ready = out.ready;
        auto& prep = out.prep;
        // A call-prepared real already holds its preparation and never counts as a worker hold.
        if (current.internalActive && current.internal.prepared) return;
        {
            const std::lock_guard stopLock(owner.mutex);
            if (owner.stopping) return;
        }
        assert(heldLowerImages == 0);
        assert(heldLowerImages < workerHeldLowerImages);
        prep = current.internalActive ? owner.prepareInternalReal(current, ready.profile)
                                       : owner.prepareGenerated(current, ready);
        if (prep.prepared || prep.acquired) ++heldLowerImages;
        assert(heldLowerImages <= workerHeldLowerImages);
    }

    void startBatch(Output& out, Clock::time_point& unmovedReady) {
        const auto& current = out.current;
        const auto& ready = out.ready;
        const auto limit = out.limit;
        workerWait = {};
        readinessShift = {};
        readyAt = {};
        slack = {};
        batchPhaseHold = {};
        batchHeld = false;
        // L3, BH2: a batch that takes no hold, or whose just-in-time mode differs from the previous batch's,
        // starts from no phase.
        if ((!ready.justInTime && !ready.batchHold) || ready.justInTime != owner.batchPhaseJustInTime)
            owner.batchPhase.reset();
        owner.batchPhaseJustInTime = ready.justInTime;
        batchShift = {};
        slotCompression = {};
        readinessMiss = false;
        staleBatch = false;
        missingContinuation = VK_NULL_HANDLE;
        readinessWait = {};
        if (ready.wait) {
            readinessWait = owner.waitForBatchReadiness(ready, limit);
            workerWait += readinessWait.elapsed;
            readinessMiss = readinessWait.result != VK_SUCCESS;
            if (readinessMiss) {
                owner.batchPhase.reset();
            } else {
                readyAt = Clock::now();
                if (current.reflexPresentId && owner.reflexMarkers.attribution)
                    owner.reflexMarkers.attribution->backlog.ready(current.reflexPresentId);
                slack = unmovedReady - readyAt;
                // A just-in-time batch starts at its phase-locked time after its readiness
                // (batch_phase.hpp). Only the quarter-interval guard after the previous real
                // output's actual start can hold it later, and the lock then follows that start.
                // A batch that is not just in time (only the cap-scheduled path, whose deadlines are the
                // cap grid, since BH3) takes the same phase-locked start with batch_hold on, and no guard
                // (the schedule spaces those). Its scheduled deadline below can hold it later.
                // batchShift below carries readiness to the batch's later outputs.
                auto start = readyAt;
                if (ready.justInTime) {
                    if (ready.batchHold) {
                        start = owner.batchPhase.start(readyAt, ready.outputInterval * static_cast<int64_t>(limit));
                    } else {
                        owner.batchPhase.reset();
                    }
                    if (havePrevious) {
                        const auto guard = previousStarted + ready.outputInterval / 4;
                        if (guard > start) {
                            start = guard;
                            if (ready.batchHold) owner.batchPhase.forceStart(start);
                        }
                    }
                } else if (ready.batchHold) {
                    start = owner.batchPhase.start(readyAt, ready.outputInterval * static_cast<int64_t>(limit));
                }
                batchHeld = ready.batchHold;
                batchPhaseHold = start - readyAt;
                readinessShift = std::max(Clock::duration{}, start - unmovedReady);
                unmovedReady += readinessShift;
                out.deadline = std::max(out.deadline, start);
                // A held batch that is not just in time starts at the later of its schedule and the
                // lock. When the schedule is later, the lock follows it, as the guard does. Never the unset maximum.
                if (!ready.justInTime && ready.batchHold && out.deadline > start &&
                        out.deadline != Clock::time_point::max())
                    owner.batchPhase.forceStart(out.deadline);
            }
        }
        staleBatch = ready.mailbox && !readinessMiss && owner.newerBatchReady(current.swapchain);
        batchShift = unmovedReady - current.deadline;
        if (ready.wait && !readinessMiss) {
            if (ready.justInTime && !ready.batchHold && !staleBatch && current.generated &&
                    limit > 1 && previousRealSwapchain == current.swapchain &&
                    previousRealSwapchain != VK_NULL_HANDLE &&
                    unmovedReady + ready.outputInterval * static_cast<int64_t>(limit - 1) <= ready.latestOutput) {
                // When G1 can run early, divide the window from the previous real's start
                // to this batch's real slot evenly. The quarter-slot guard already applied
                // to G1 bounds how much these intervals can shrink.
                slotCompression = std::max(Clock::duration{},
                    (ready.outputInterval - (unmovedReady - previousStarted)) / static_cast<int64_t>(limit));
                unmovedReady += slotCompression * static_cast<int64_t>(limit - 1);
                out.deadline = std::max(out.deadline, unmovedReady);
            }
        }
    }

    bool shouldSkip(const Batch& batch, const Output& out) const {
        const auto& current = out.current;
        const auto& ready = out.ready;
        const auto& prep = out.prep;
        const auto index = out.index;
        // Decide before even an early acquire. Only a private real can be released without
        // returning a lower image. A mixed batch that already presented a frame keeps its real.
        return mailboxDrop(ready.mailbox, staleBatch) && !prep.prepared && !prep.settled &&
            (current.generated ? current.copyActive :
                current.internalActive && index > 0 &&
                std::all_of(batch.aggregate.calls.begin(), batch.aggregate.calls.begin() + index,
                    [](const Call& call) { return call.skipReason == SkipReason::Mailbox; }) &&
                owner.canReplaceReal(current.metadata));
    }

    void prepareOutput(Batch& batch, Output& out) {
        const auto& current = out.current;
        const auto& ready = out.ready;
        auto& prep = out.prep;
        // A real copied at its present call was prepared at admission. Its preparation is the call's outcome:
        // a lower image and wait to present, or a settled error. The worker never acquires or submits for it, and it
        // does not count toward heldLowerImages.
        if (current.internalActive && current.internal.prepared) {
            prep.settled = current.internal.preparedError < 0;
            prep.prepared = !prep.settled;
            prep.error = current.internal.preparedError;
            prep.lowerIndex = current.internal.preparedLower;
            prep.presentWait = current.internal.preparedWait;
        }
        out.earlyGenerated = current.copyActive && current.copy.internalImages && ready.overlap;
        // The batch's unmoved deadline after its readiness (today's deadline with no correction).
        auto unmovedReady = out.unmovedDeadline;
        if (out.first) startBatch(out, unmovedReady);
        if (prep.acquired && current.copy.acquireProbe)
            current.copy.acquireProbe->sample(current.copy.device,
                prep.copyAcquireReturned, prep.copyAcquireBounds);
        out.mailboxSkip = shouldSkip(batch, out);
        if (out.mailboxSkip && current.generated)
            batch.mailboxSlot = std::min(batch.mailboxSlot, unmovedReady);
        out.abortOutput = owner.terminalError < 0 && !prep.prepared && !prep.settled;
        if (!out.abortOutput && !out.mailboxSkip && !ready.acquireAtDeadline && (current.internalActive || out.earlyGenerated) &&
                !readinessMiss && !prep.prepared && !prep.settled)
            prepareCopy(out);
        out.scheduledDeadline = out.deadline;
        // TF2 (waitForImage): no give-up window; a generated output waits for its lower image.
        if (!ready.waitForImage && current.copyActive && unmovedReady != Clock::time_point::max()) {
            out.giveUpAt = unmovedReady + current.copy.giveUp;
            // Generated outputs may start up to a quarter output interval before the
            // batch limit. FIFO still shows each image at least one refresh.
            if (ready.latestOutput != Clock::time_point::max())
                out.giveUpAt = std::min(out.giveUpAt, ready.latestOutput - ready.outputInterval / 4);
        }
        waitForSlot(batch, out);
    }

    void waitForSlot(const Batch& batch, Output& out) {
        const auto& current = out.current;
        const auto& ready = out.ready;
        const auto limit = out.limit;
        const auto index = out.index;
        const auto& prep = out.prep;
        // No clear before the deadline wait, so a queued backlog survives the head's first deadline. The
        // flag is updated when this output finishes. MB1: a mailbox-skipped output does not wait for its deadline.
        if (!out.abortOutput && !readinessMiss && !prep.settled && !out.mailboxSkip && !out.meteringNoWait) {
            auto waitStarted = Clock::now();
            // Try one early acquire and copy. A busy image falls through to the
            // original deadline path. Never move an output or a batch anchor.
            if (ready.copyPhase != CopyPhase::Off && out.copyTail && current.internalActive && !prep.prepared &&
                    !current.metadata.hasMetering &&
                    !owner.realLeadOn && !staleBatch && !ready.batchHold && ready.acquireAtDeadline &&
                    limit == 2 && index == 1 && batch.aggregate.calls[0].result >= 0 &&
#if defined(VK_EXT_present_timing)
                    !current.metadata.hasTiming &&
#endif
                    out.deadline != Clock::time_point::max() && waitStarted < out.deadline) {
                const auto advance = ready.copyPhase == CopyPhase::Fixed ? fixedCopyAdvanceNs :
                    copyPhaseAdvanceNs(priorRealSlot, priorRealMarker,
                        steadyNanoseconds(batch.aggregate.calls[0].started), steadyNanoseconds(out.deadline));
                if (advance) {
                    const auto early = out.deadline - std::chrono::nanoseconds{advance};
                    if (early > waitStarted) owner.waitForOutputDeadline(lock, ready, early);
                    const auto woke = Clock::now();
                    if (woke < out.deadline) {
                        workerWait += woke - waitStarted;
                        out.copyPhaseNs = advance;
                        prepareCopy(out);
                        waitStarted = Clock::now();
                    }
                }
            }
            if (!prep.settled) {
                auto wake = out.deadline;
                if (owner.outputQueue && ready.commitLeadUs && ready.copyPhase == CopyPhase::Off && !owner.realLeadOn)
                    wake = dma::commitWake(out.deadline, waitStarted, ready.outputInterval, ready.commitLeadUs);
                out.timedCommit = wake < out.deadline;
                owner.waitForOutputDeadline(lock, ready, wake);
            }
            workerWait += Clock::now() - waitStarted;
        }
    }

    void describeOutput(const Output& out, const Job& job, Completion& result) {
        const auto& current = out.current;
        const auto& metadata = current.metadata;
        const auto& ready = out.ready;
        const auto first = out.first;
        result.source = ready.source;
        result.enqueued = current.enqueued;
        result.readinessChecked = first && ready.wait;
        result.readinessStarted = readinessWait.started;
        result.readinessFinished = readinessWait.finished;
        result.readinessDeadline = ready.deadline;
        result.readinessResult = readinessWait.result;
        result.scheduled = out.scheduledDeadline;
        result.timedCommit = out.timedCommit;
        result.meteringNoWait = out.meteringNoWait;
        result.copyPhaseNs = out.copyPhaseNs;
        result.swapchain = job.swapchain;
        result.generated = job.generated;
        result.appPresentId = job.generated ? 0 : applicationIdOf(metadata);
        result.backendFrame = current.backendFrame;
        result.phase = current.phase;
        result.workerCopy = job.copyActive || job.directGenerated;
        result.callPrepared = job.internalActive && job.internal.prepared;
        result.generatedPrepared = job.directGenerated;
        result.outputQueue = owner.lowerQueue();
        result.lateReadiness = first && readinessWait.readyInExtension;
        result.arrival = first ? ready.arrival : Clock::time_point{};
#if defined(VK_EXT_present_timing)
        const auto& timing = out.timing;
        // The timing this output forwards, copied for its output record. The three present paths below all use the chain
        // built above, so one copy covers them. Without a request the fields stay zero.
        if (timing.kind != TimingKind::None) {
            result.timingTarget = timing.info.targetTime;
            result.timingFlags = timing.info.flags;
            result.timingStage = timing.info.targetTimeDomainPresentStage;
            result.timingDomainId = timing.info.timeDomainId;
            result.timingKind = static_cast<uint8_t>(timing.kind);
        }
#endif
    }

    // These pNext nodes borrow the output snapshot and stay alive through the lower call.
    void submitOutput(const Batch& batch, Output& out, Job& job, Completion& result) {
        const auto& current = out.current;
        const auto& metadata = current.metadata;
        const void* chain{};
#if defined(VK_NV_present_metering)
        VkSetPresentConfigNV metering{
            .sType = VK_STRUCTURE_TYPE_SET_PRESENT_CONFIG_NV,
            .numFramesPerBatch = metadata.framesPerBatch,
        };
        if (metadata.hasMetering) chain = &metering;
#endif
        VkSwapchainPresentFenceInfoEXT fences{
            .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_FENCE_INFO_EXT,
            .swapchainCount = 1, .pFences = &metadata.fence,
        };
        if (metadata.hasFence) { fences.pNext = chain; chain = &fences; }
        // With the on-screen gate the application's ID nodes are not forwarded. One node
        // carries the lower ID instead; its value is written under queue->mutex at the present.
        uint64_t onScreenLowerId{};
        VkPresentIdKHR id{
            .sType = VK_STRUCTURE_TYPE_PRESENT_ID_KHR,
            .pNext = chain, .swapchainCount = 1, .pPresentIds = &metadata.id,
        };
        if (metadata.hasId && !owner.onScreenIds) chain = &id;
#if defined(VK_KHR_present_id2)
        VkPresentId2KHR id2{
            .sType = VK_STRUCTURE_TYPE_PRESENT_ID_2_KHR,
            .pNext = chain, .swapchainCount = 1, .pPresentIds = &metadata.id2,
        };
        if (metadata.hasId2 && !owner.onScreenIds) chain = &id2;
        VkPresentId2KHR onScreenNode{
            .sType = VK_STRUCTURE_TYPE_PRESENT_ID_2_KHR,
            .pNext = chain, .swapchainCount = 1, .pPresentIds = &onScreenLowerId,
        };
        if (owner.onScreenIds) chain = &onScreenNode;
#endif
        VkSwapchainPresentModeInfoEXT mode{
            .sType = VK_STRUCTURE_TYPE_SWAPCHAIN_PRESENT_MODE_INFO_EXT,
            .pNext = chain, .swapchainCount = 1,
            .pPresentModes = metadata.hasMode ? &metadata.mode : &pendingMode,
        };
        if (metadata.hasMode || pendingModeSwapchain == current.swapchain) chain = &mode;
#if defined(VK_EXT_present_timing)
        auto& timing = out.timing;
        timing = timingForOutput(current, batch, relativeTiming, absoluteTiming);
        VkPresentTimingsInfoEXT timings{
            .sType = VK_STRUCTURE_TYPE_PRESENT_TIMINGS_INFO_EXT,
            .pNext = chain, .swapchainCount = 1, .pTimingInfos = &timing.info,
        };
        if (timing.kind != TimingKind::None) chain = &timings;
#endif
#if defined(VK_NV_present_metering)
        // A remembered timing target takes precedence over either benchmark mode.
        const bool meterPair = current.copy.metering != GeneratedCopy::Metering::Off && out.first && out.limit == 2 &&
#if defined(VK_EXT_present_timing)
            timing.kind == TimingKind::None &&
#endif
            current.copyActive && current.generated && !metadata.hasMetering;
        if (meterPair) {
            metering.pNext = chain;
            metering.numFramesPerBatch = 2;
            chain = &metering;
        }
#endif
        describeOutput(out, job, result);
        // An unsubmitted signal must never become the next job's binary wait.
        // Every later staged semaphore has its own producer on the game queue.
        if (out.abortOutput && !job.internalActive) {
            result.skipped = true;
            result.skipReason = SkipReason::Error;
            result.result = owner.terminalError;
            result.imageIndex = job.image;
            result.started = Clock::now();
            const std::lock_guard queueLock(owner.queue->mutex);
            if (job.copyActive) {
                owner.drainGeneratedLocked(job.copy, false, missingContinuation, result);
            } else {
                const auto waits = job.wait == missingContinuation ? std::span<const VkSemaphore>{}
                    : std::span<const VkSemaphore>{&job.wait, 1};
                const auto drained = owner.drainFailedLocked(owner.terminalError, waits, metadata.fence);
                if (drained != VK_SUCCESS) result.unsubmittedPresentFence = metadata.fence;
                result.fenceHandled = true;
            }
            result.finished = Clock::now();
        } else if (job.internalActive) {
            submitReal(out, job, result, chain, onScreenLowerId);
        } else {
            submitGenerated(out, job, result, chain, onScreenLowerId
#if defined(VK_NV_present_metering)
                , meterPair ? &metering : nullptr
#endif
            );
        }
    }

    void submitReal(const Output& out, Job& job, Completion& result, const void* chain, uint64_t& onScreenLowerId) {
        const auto& ready = out.ready;
        const auto& prep = out.prep;
        const auto& metadata = out.current.metadata;
        if (out.mailboxSkip || out.abortOutput) {
            // Consume a submitted continuation and release the private real without
            // a lower acquire, copy, present or deadline wait.
            result.workerCopy = true;
            result.skipped = true;
            result.imageIndex = UINT32_MAX;
            const std::lock_guard queueLock(owner.queue->mutex);
            result.started = Clock::now();
            result.result = profiledLockCall(ready.profile, result.lockSubmitNs, [&] {
                return job.internal.abandon(job.internal.owner.get(), owner.queue->queue,
                    job.internal.applicationIndex, job.wait == missingContinuation ? VK_NULL_HANDLE : job.wait);
            });
            if (out.abortOutput && result.result == VK_SUCCESS) result.result = owner.terminalError;
            result.finished = Clock::now();
            result.skipReason = result.result == VK_SUCCESS ? SkipReason::Mailbox : SkipReason::Error;
            owner.batchPhase.reset();
        } else if (prep.settled) {
            // The preparation ended the job. Nothing was waited or presented. FI2: a call-prepared
            // real's copy was made at its present call, so it is not a worker copy.
            result.workerCopy = !result.callPrepared;
            result.imageIndex = prep.lowerIndex;
            result.skipped = true;
            result.skipReason = SkipReason::Error;
            result.started = result.finished = Clock::now();
            result.result = prep.error;
            result.lockAcquireNs = prep.acquireNs;
            result.lockSubmitNs = prep.submitNs;
        } else if (prep.prepared) {
            // The lower image was acquired and copied before the deadline: only the present remains. FI2: a
            // call-prepared real was copied at its present call, so it is not a worker copy.
            result.workerCopy = !result.callPrepared;
            result.internalPrepared = true;
            result.lockAcquireNs = prep.acquireNs;
            result.lockSubmitNs = prep.submitNs;
            result.copyAcquireReturned = prep.copyAcquireReturned;
            result.copySubmitStarted = prep.copySubmitStarted;
            result.copySubmitReturned = prep.copySubmitReturned;
            if (ready.trace) result.queueLockStarted = Clock::now();
            const std::lock_guard queueLock(owner.queue->mutex);
            if (ready.trace) result.queueLockAcquired = Clock::now();
            bool drained = false;
            const VkResult rejected = job.internal.rejectPrepared
                ? job.internal.rejectPrepared(job.internal.owner.get(), prep.presentWait, metadata.fence, drained)
                : VK_SUCCESS;
            if (rejected == VK_SUCCESS) {
                owner.presentLower(job, ready, chain, prep.lowerIndex, prep.presentWait, result, &onScreenLowerId,
                    out.unmovedDeadline);
            } else {
                result.fenceHandled = true;
                if (!drained) result.unsubmittedPresentFence = metadata.fence;
                result.imageIndex = prep.lowerIndex;
                result.skipped = true;
                result.skipReason = SkipReason::Error;
                result.started = result.finished = Clock::now();
                result.result = rejected;
            }
        } else {
            owner.presentInternalReal(job, ready, chain, result, &onScreenLowerId, out.unmovedDeadline);
        }
    }

    VkResult pollGeneratedImage(const Output& out, Job& job, Completion& result,
            uint32_t& image, SkipReason& skipWhy) {
        const auto& ready = out.ready;
        VkResult acquireResult = VK_NOT_READY;
        lock.lock();
        if (readinessMiss) skipWhy = SkipReason::Readiness;
        else if (owner.stopping) skipWhy = SkipReason::Stopping;
        else if (out.mailboxSkip) skipWhy = SkipReason::Mailbox;
        lock.unlock();
        // At least one attempt is made unless readiness, stopping or a mailbox drop (MB1) already skipped.
        while (skipWhy == SkipReason::None) {
            {
                const std::lock_guard queueLock(owner.queue->mutex);
                // Timed and noted only with history; not-ready and timed-out polls are not noted.
                const bool noted = owner.queue->history;
                const auto acquireStarted = noted ? Clock::now() : Clock::time_point{};
                owner.queue->beginCall(lowerOpAcquireGenerated, UINT32_MAX);
                acquireResult = acquireGenerated(job, ready.profile, image,
                    result.lockAcquireNs, result.copyAcquireReturned, result.copyAcquireBounds);
                owner.queue->endCall();
                if (noted && acquireResult != VK_NOT_READY && acquireResult != VK_TIMEOUT) {
                    const bool gotImage = acquireResult == VK_SUCCESS || acquireResult == VK_SUBOPTIMAL_KHR;
                    owner.queue->noteLower(lowerOpAcquireGenerated, job.swapchain,
                        gotImage ? image : UINT32_MAX, acquireResult, ready.source,
                        steadyNanoseconds(acquireStarted), steadyNanoseconds(Clock::now()));
                }
            }
            // TF1 (trueFifo, FIFO only): a due generated output without a free lower image keeps the worker
            // behind schedule. TF2 (waitForImage) makes it wait in every present mode. TF3: the flag is
            // written under mutex, like updateQueuedLocked, so the two writes cannot interleave.
            if (ready.trueFifo && (acquireResult == VK_NOT_READY || acquireResult == VK_TIMEOUT)) {
                lock.lock();
                owner.lowerWaiting = true;
                owner.behind->set(true);
                lock.unlock();
            }
            if (acquireResult < 0 || acquireResult == VK_SUCCESS ||
                    acquireResult == VK_SUBOPTIMAL_KHR)
                break;
            if (Clock::now() >= out.giveUpAt) {
                // No lower image by the end of the window: the output is skipped.
                skipWhy = SkipReason::Acquire;
                break;
            }
            lock.lock();
            const bool stopped = owner.stopping;
            lock.unlock();
            if (stopped) { skipWhy = SkipReason::Stopping; break; }
            std::this_thread::sleep_for(std::chrono::microseconds{250});
        }
        return acquireResult;
    }

    void submitGenerated(const Output& out, Job& job, Completion& result, const void* chain, uint64_t& onScreenLowerId
#if defined(VK_NV_present_metering)
            , VkSetPresentConfigNV* metering
#endif
            ) {
        const auto& ready = out.ready;
        const auto& prep = out.prep;
        VkResult skipResult = out.earlyGenerated && prep.settled ? prep.error : VK_SUCCESS;
        bool acquired = out.earlyGenerated && prep.acquired;
        bool copyPending{};
        const bool generatedPrepared = out.earlyGenerated && prep.prepared;
        if (out.earlyGenerated) {
            result.lockAcquireNs = prep.acquireNs;
            result.lockSubmitNs = prep.submitNs;
        }
        if (generatedPrepared) {
            job.image = prep.lowerIndex;
            job.wait = prep.presentWait;
            result.generatedPrepared = true;
            result.copyAcquireReturned = prep.copyAcquireReturned;
            result.copySubmitStarted = prep.copySubmitStarted;
            result.copySubmitReturned = prep.copySubmitReturned;
            result.copyAcquireBounds = prep.copyAcquireBounds;
        }
        // Readiness, stopping and mailbox replacement can skip unprepared outputs.
        // With waitForImage, polling continues until an image is available, an error occurs,
        // or the worker stops.
        SkipReason skipWhy = SkipReason::None;
        if (job.copyActive && !generatedPrepared && !prep.settled) {
            uint32_t image{};
            const auto acquireResult = pollGeneratedImage(out, job, result, image, skipWhy);
            acquired = acquireResult == VK_SUCCESS || acquireResult == VK_SUBOPTIMAL_KHR;
            if (acquireResult < 0) {
                skipResult = acquireResult;
            } else if (acquired && image < job.copy.imageCount) {
                job.image = image;
                job.wait = job.copy.presentWaits.at(image);
                copyPending = true;
            } else if (acquired) {
                // The image cannot be returned, so it is reported as an error.
                skipResult = VK_ERROR_UNKNOWN;
            }
        }
        result.imageIndex = job.image;
        result.presentWait = job.wait;
        const VkPresentInfoKHR info{
            .sType = VK_STRUCTURE_TYPE_PRESENT_INFO_KHR,
            .pNext = chain,
            .waitSemaphoreCount = 1, .pWaitSemaphores = &job.wait,
            .swapchainCount = 1, .pSwapchains = &job.swapchain,
            .pImageIndices = &job.image,
        };
        {
            if (ready.trace) result.queueLockStarted = Clock::now();
            const std::lock_guard queueLock(owner.queue->mutex);
            if (ready.trace) result.queueLockAcquired = Clock::now();
            bool presentOutput = !job.copyActive || generatedPrepared;
            if (job.copyActive && !generatedPrepared) {
                if (copyPending) {
                    const VkResult copied = profiledLockCall(ready.profile, result.lockSubmitNs, [&] {
                        return submitGeneratedWork(*owner.queue, job.copy, true,
                            job.copy.copies.at(job.image), job.wait, job.image,
                            0, ready.source);
                    }, &result.copySubmitReturned, &result.copySubmitStarted);
                    presentOutput = copied == VK_SUCCESS;
                    if (copied < 0) skipResult = copied;
                }
                if (!presentOutput) {
                    // The same rule as result.skipReason below, computed before the signal.
                    const auto signalReason = static_cast<uint8_t>(
                        skipResult < 0 || skipWhy == SkipReason::None ? SkipReason::Error : skipWhy);
                    const VkResult signalled = profiledLockCall(ready.profile, result.lockSubmitNs, [&] {
                        return retryAllocationFailure([&] {
                            return submitGeneratedWork(*owner.queue, job.copy,
                                acquired, VK_NULL_HANDLE, VK_NULL_HANDLE, UINT32_MAX,
                                signalReason, ready.source);
                        });
                    });
                    if (signalled < 0) {
                        owner.terminalError = signalled;
                        if (allocationFailure(signalled)) {
                            owner.drainGeneratedLocked(job.copy, acquired, missingContinuation, result);
                        } else {
                            missingContinuation = job.copy.continuation;
                            result.unsubmittedRenderFence = job.copy.fence;
                        }
                    }
                    if (skipResult == VK_SUCCESS) skipResult = signalled;
                }
            }
            if (presentOutput) {
                if (job.copy.acquireProbe)
                    job.copy.acquireProbe->sample(job.copy.device,
                        result.copyAcquireReturned, result.copyAcquireBounds);
                result.started = Clock::now();
                // The lower ID of this present, handed out under queue->mutex.
                if (owner.onScreenIds) onScreenLowerId = owner.onScreenIds->allocate();
                owner.queue->beginCall(lowerOpPresentGenerated, job.image);
                result.presentId = present_diagnostics::lowerPresentId(chain);
                owner.submitLowerLocked(job, ready, info, result);
                owner.queue->endCall();
                result.finished = Clock::now();
#if defined(VK_NV_present_metering)
                if (metering && !result.skipped) {
                    result.meteringFrames = 2;
                    result.meteringFeedback = metering->presentConfigFeedback;
                }
#endif
                if (job.copy.acquireProbe)
                    job.copy.acquireProbe->sample(job.copy.device,
                        result.copyAcquireReturned, result.copyAcquireBounds);
                priorRealMarker = owner.outputQueue ? 0 : owner.queue->markPresentLocked(
                    ready.context, ready.source, result.feedback, job.generated);
                owner.noteLeadCallLocked(ready, job.generated, result.started, out.unmovedDeadline);
                owner.observeRealLeadLocked(ready.context);
                if (owner.onScreenIds)
                    owner.noteOnScreenLocked(job, ready, onScreenLowerId, result.result);
                // The generated lower present, noted only with history.
                if (owner.queue->history)
                    owner.queue->noteLower(lowerOpPresentGenerated, job.swapchain, job.image, result.result,
                        ready.source, steadyNanoseconds(result.started), steadyNanoseconds(result.finished));
                if (ready.profile) result.lockPresentNs = nanosecondsOf(result.finished - result.started);
                if (ready.copyStatus && ready.copyFence) {
                    result.copyChecked = true;
                    result.copyStatus = ready.copyStatus(ready.device, ready.copyFence);
                    result.copySampledAt = Clock::now();
                }
            } else {
                result.skipped = true;
                // An acquire, copy or signal error outranks the skip decision.
                result.skipReason = skipResult < 0 || skipWhy == SkipReason::None
                    ? SkipReason::Error : skipWhy;
                result.started = Clock::now();
                result.finished = result.started;
                result.result = skipResult;
            }
        }
    }

    void finishDelivery(const Output& out, const Job& job, Completion& result) {
        const auto& metadata = out.current.metadata;
        if (result.skipReason == SkipReason::Mailbox && !job.generated && metadata.hasMode) {
            pendingModeSwapchain = job.swapchain;
            pendingMode = metadata.mode;
        } else if (!result.skipped && pendingModeSwapchain == job.swapchain) {
            pendingModeSwapchain = VK_NULL_HANDLE;
        }
        // A real that presented with its lead keeps the lead as its offset, so unmovedStart() stays the unmoved start.
        if (out.leadOutput && !result.skipped) result.offset = out.appliedLead;
        // A prepared output still presents during stop/retirement unless the lower
        // swapchain has already failed and the copy wait was drained locally.
        heldLowerImages = 0;
        // A skipped job signals its fence once after its own copy, abandon or skip.
        // A lower present that enqueued work never gets a second signal.
        // A rejected copy or failed lower present owns its fence and binary wait together.
        if (result.skipped && !result.fenceHandled && metadata.hasFence && metadata.fence) {
            assert(owner.queueSubmit != nullptr);
            const std::lock_guard queueLock(owner.queue->mutex);
            const auto signalled = submitPresentRelease(metadata.fence, [&] {
                return signalUnforwardedPresentFence(owner.queueSubmit, owner.queue->queue, metadata.fence);
            });
            if (signalled < 0) result.unsubmittedPresentFence = metadata.fence;
            if (signalled < 0 && result.result == VK_SUCCESS) {
                result.result = signalled;
                result.skipReason = SkipReason::Error;
            }
        }
        if (applicationIdentified(metadata)) {
            {
                // Batches are presented in order, so this is the oldest unsubmitted record with these IDs.
                const std::lock_guard deliveryLock(owner.delivery->mutex);
                if (result.skipReason == SkipReason::Mailbox)
                    owner.delivery->replaced[owner.delivery->replacedCount++] = applicationIdOf(metadata);
                owner.delivery->submitLocked(metadata.hasId ? metadata.id : 0,
                    metadata.hasId2 ? metadata.id2 : 0, result.result, workerWait);
            }
            owner.delivery->changed.notify_all();
        }
    }

    void publishLocked(Batch& batch, const Output& out, const Completion& result) {
        const auto& ready = out.ready;
        const auto& current = out.current;
        const auto index = out.index;
        batch.aggregate.source = ready.source;
        batch.aggregate.outputInterval = ready.outputInterval;
        batch.aggregate.justInTime = ready.justInTime;
        batch.aggregate.held = batchHeld;
        batch.aggregate.batchPhaseHold = batchPhaseHold;
        batch.aggregate.readinessShift = readinessShift;
        batch.aggregate.readyAt = readyAt;
        batch.aggregate.slack = slack;
        batch.aggregate.readinessMiss = readinessMiss;
        if (readinessWait.result < 0) batch.aggregate.result = readinessWait.result;
        if (batch.aggregate.count == 0) batch.aggregate.started = result.started;
        batch.aggregate.finished = result.finished;
        if (batch.aggregate.result >= 0 && (result.result < 0 || batch.aggregate.result == VK_SUCCESS))
            batch.aggregate.result = result.result;
        batch.aggregate.calls[batch.aggregate.count++] = result;
        ++batch.consumed;
        // TF1b ends with its output. TF3 counts this output as presented for the batch before the newest.
        owner.lowerWaiting = false;
        owner.updateQueuedLocked();
        if (batch.consumed == batch.produced) lastBatchFinished = Clock::now();
        // The worker is done with an internal real job; drop its owner reference.
        batch.jobs[index].internal = {};
#if defined(VK_EXT_present_timing)
        recordOutputTimingLocked(current, result, out.timing, relativeTiming, absoluteTiming);
#endif
        if (!result.skipped) {
            previousStarted = result.startedUnsnapped();
            previousFinished = result.finished;
            // Use the earlier of the scheduled slot and the actual start as the next batch anchor.
            // Take back any real present lead to keep the next batch on the planned cadence.
            // Driver pacing removes only the intra-pair wait. Keep the next batch's nominal anchor.
            previousScheduled = out.meteringNoWait ? out.unmovedDeadline :
                std::min(result.scheduled, result.startedUnsnapped()) - result.offset;
            havePrevious = true;
        }
        previousRealSwapchain = !current.generated && !result.skipped && result.result >= VK_SUCCESS
            ? current.swapchain : VK_NULL_HANDLE;
        owner.retireFinishedHeadsLocked();
        owner.changed.notify_all();
    }
};

void DeferredPresent::run() {
    present_diagnostics::registerDeferredWorkerThread();
    Worker(*this).run();
}

}

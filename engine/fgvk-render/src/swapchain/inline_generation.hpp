/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <string_view>

namespace fgvk::layer {

// FI1: frame generation attaches to the application's device and queue, on by default. FGVK_FG_INLINE=0 turns it off
// and keeps the separate private device, with the descriptor backend and its queues as they were. Only the exact value
// "0" is off: unset (null), empty and every other value attach.
[[nodiscard]] constexpr bool parseInlineGenerationSwitch(const char* value) noexcept {
    return !(value && std::string_view(value) == "0");
}

// Read once per process.
[[nodiscard]] inline bool inlineGenerationRequested() noexcept {
    static const bool requested = parseInlineGenerationSwitch(std::getenv("FGVK_FG_INLINE"));
    return requested;
}

// An attached backend records on the application's queue, so the source copy is submitted before its batch. A batch
// that waits on a timeline value the copy has not signalled yet would block that queue. A detached copy follows its batch.
[[nodiscard]] constexpr bool sourceCopyPrecedesSchedule(const bool attached) noexcept {
    return attached;
}

// Release value of a batch scheduled after its source copy. The copy advanced the timeline index past its own value S,
// so the index is S + 1 here, and the batch signals S + 1 .. S + G for G outputs. The release value is S + G.
[[nodiscard]] constexpr uint64_t attachedSourceReleaseValue(const uint64_t timelineIndexAfterCopy,
        const size_t scheduledCount) noexcept {
    return timelineIndexAfterCopy - 1 + scheduledCount;
}

// Where a failed schedule presents from. An attached copy has already consumed the application's wait semaphores, so
// it presents through the copy's post-copy semaphore only. A detached failure happens before any copy, so today's
// native routes apply unchanged.
enum class ScheduleFailureRoute : uint8_t {
    NativeOnly,            // detached: present the application image natively
    NativeWithRetirement,  // detached: retire preacquired images, waiting on the application's semaphores
    PostCopyOriginal,      // attached: present the original image through the copy's post-copy semaphore
    PostCopyRetirement,    // attached: retire preacquired images, waiting on the copy's post-copy semaphore
};

[[nodiscard]] constexpr ScheduleFailureRoute scheduleFailureRoute(const bool attached,
        const bool preacquiredRetirement) noexcept {
    if (attached)
        return preacquiredRetirement ? ScheduleFailureRoute::PostCopyRetirement
                                     : ScheduleFailureRoute::PostCopyOriginal;
    return preacquiredRetirement ? ScheduleFailureRoute::NativeWithRetirement
                                 : ScheduleFailureRoute::NativeOnly;
}

// FI4: the signal that output i waits for before its copy. A worker copy or skip signals its copied semaphore, every other
// output (a direct call copy or a present-thread copy) signals the post-copy chain. Each output waits what its predecessor
// signalled, so the two chains join at any boundary between kinds.
enum class ChainSignal : uint8_t { None, Copied, PostCopy };

[[nodiscard]] constexpr ChainSignal chainSignalBefore(const bool first, const bool previousWorker) noexcept {
    if (first)
        return ChainSignal::None;
    return previousWorker ? ChainSignal::Copied : ChainSignal::PostCopy;
}

// FI2: one more output may be held at the call when the outputs already held, plus this one, stay within the budget.
// A batch's generated output is checked against the held count before it. Its real output is checked against the
// count after the generated output, so the real needs held + 2 <= budget with the held count from before the batch.
[[nodiscard]] constexpr bool inlineCallHoldFits(const size_t heldOutputs, const uint32_t budget) noexcept {
    return heldOutputs + 1 <= budget;
}

// Outcome of the call-side copy attempt, including the reason for worker fallback.
enum class InlineCallOutcome : uint8_t { None, Call, Budget, Lock, Acquire, Cascade, Other };

[[nodiscard]] constexpr bool inlineCallServed(const InlineCallOutcome outcome) noexcept {
    return outcome == InlineCallOutcome::Call;
}

// FP1: the reason an unserved output counts under. An output that was never attempted counts as other.
[[nodiscard]] constexpr InlineCallOutcome inlineCallFallbackReason(const InlineCallOutcome outcome) noexcept {
    return outcome == InlineCallOutcome::None || inlineCallServed(outcome) ? InlineCallOutcome::Other : outcome;
}

// FP1 rule 2: budgetFits is the budget check, lockMissed a failed queue try-lock,
// acquired a successful lower acquire, and notReady its NOT_READY or TIMEOUT. A budget refusal wins over the lock, and an
// error that is not a not-ready result is other.
[[nodiscard]] constexpr InlineCallOutcome classifyGeneratedAttempt(const bool budgetFits, const bool lockMissed,
        const bool acquired, const bool notReady) noexcept {
    if (!budgetFits) return InlineCallOutcome::Budget;
    if (lockMissed) return InlineCallOutcome::Lock;
    if (acquired) return InlineCallOutcome::Call;
    if (notReady) return InlineCallOutcome::Acquire;
    return InlineCallOutcome::Other;
}

// FP1: the result of one call-side copy attempt. NotReady leaves the image for the worker and is an acquire fallback;
// Error (a refusal, a missing owner, an acquire or submit error) is other.
enum class CallCopyStatus : uint8_t { Done, NotReady, Error };

// FP1 rule 2, a real output. A real whose generated output fell back is a cascade and is never attempted.
[[nodiscard]] constexpr InlineCallOutcome classifyRealAttempt(const bool eligible, const bool budgetFits,
        const bool lockMissed, const CallCopyStatus status) noexcept {
    if (!eligible) return InlineCallOutcome::Cascade;
    if (!budgetFits) return InlineCallOutcome::Budget;
    if (lockMissed) return InlineCallOutcome::Lock;
    switch (status) {
    case CallCopyStatus::Done: return InlineCallOutcome::Call;
    case CallCopyStatus::NotReady: return InlineCallOutcome::Acquire;
    case CallCopyStatus::Error: break;
    }
    return InlineCallOutcome::Other;
}

// Outcome of a zero-timeout lower acquire. Fence means the slot fence has yet to signal,
// and Acquire means the driver returned NOT_READY or TIMEOUT.
enum class LowerPoll : uint8_t { Acquired, Fence, Acquire, Error };

// XH2a: the worker's polls of a real for a lower image that found none, taken for one window, by LowerPoll reason (Acquired is
// the success and is not counted). waitMaxUs is the longest wait of a worker real, from its first poll that found none to the
// poll that ended it, in us. The window keeps the maximum of the takes it is given.
struct WorkerRealPollCounts {
    size_t fence{};
    size_t acquire{};
    size_t error{};
    size_t waitMaxUs{};
};

// PT1: the relative application targets the worker forwarded and presented, taken for one window. real counts the reals whose
// target went through the batch split (zero generated outputs keep the whole target), generated counts the generated outputs
// that carried their share. The last targets are in ns, from the last take that forwarded one of that kind.
struct TimingRelativeCounts {
    size_t real{};
    size_t generated{};
    uint64_t realLastNs{};
    uint64_t generatedLastNs{};
};

// PT2: the absolute-target counts for one window. generated counts the generated outputs that carried their share of the
// last absolute interval, and generatedLeadNs is the last share forwarded in ns. The app counts are the application's target
// kinds on the worker reals that presented: relative, absolute and zero (a timing request with targetTime 0).
struct TimingAbsoluteCounts {
    size_t generated{};
    uint64_t generatedLeadNs{};
    size_t appRelative{};
    size_t appAbsolute{};
    size_t appZero{};
};

}  // namespace fgvk::layer

/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include <algorithm>
#include <charconv>
#include <chrono>
#include <string_view>

namespace dma {
using CommitClock = std::chrono::steady_clock;

inline unsigned parseCommitLead(std::string_view text) noexcept {
    unsigned us{};
    if (text.empty()) return 0;
    const auto end = text.data() + text.size();
    const auto parsed = std::from_chars(text.data(), end, us);
    return parsed.ec == std::errc{} && parsed.ptr == end && us <= 2000 ? us : 0;
}

// Leave the scheduled slot in place. Only the worker wake can move earlier.
inline CommitClock::time_point commitWake(CommitClock::time_point deadline,
        CommitClock::time_point now, CommitClock::duration interval, unsigned leadUs) noexcept {
    if (!leadUs || deadline <= now || deadline == CommitClock::time_point::max() ||
            interval <= CommitClock::duration::zero()) return deadline;
    const auto lead = std::min<CommitClock::duration>(std::chrono::microseconds(leadUs), interval / 4);
    return std::max(now, deadline - lead);
}

// The feedback observer invokes the present callback synchronously on the
// worker. Scope the target to that call without extending Vulkan's pNext chain.
struct CommitTarget {
    inline static thread_local CommitClock::time_point current{};
    CommitClock::time_point previous = current;
    explicit CommitTarget(CommitClock::time_point target) { current = target; }
    ~CommitTarget() { current = previous; }
    CommitTarget(const CommitTarget&) = delete;
    CommitTarget& operator=(const CommitTarget&) = delete;
};
} // namespace dma

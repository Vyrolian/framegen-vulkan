/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

// SG1: the screen's progress through one swapchain's frame sources, for the game's Reflex sleep gate (reflex_fifo_hold.hpp).
// WaylandPresentationFeedback notes every output of the swapchain that is presented or discarded (a discarded output has left
// the queue too). The sleep gate waits until the screen has shown an output of a source it names. The state is only the context
// of the newest note and the highest source shown in it, so nothing here allocates.

#include <algorithm>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <mutex>

namespace fgvk::layer {

class ScreenFrames {
public:
    using Clock = std::chrono::steady_clock;

    // An output of `source` in `context` left the queue, presented or discarded. A new context restarts the count at its source.
    void note(const uint64_t context, const uint64_t source) {
        {
            const std::lock_guard lock(mutex);
            if (context != this->context) {
                this->context = context;
                shown = source;
            } else {
                shown = std::max(shown, source);
            }
        }
        changed.notify_all();
    }

    // Waits until `source` or a newer one of `context` is shown, or until the noted context is not `context` (a new context does
    // not hold), or the frames are stopped, or `until` passes. Returns true unless it timed out. Before any note the noted context
    // is zero, so a wait for a real context returns at once.
    [[nodiscard]] bool waitShown(const uint64_t context, const uint64_t source, const Clock::time_point until) {
        std::unique_lock lock(mutex);
        return changed.wait_until(lock, until, [&] {
            return this->context != context || shown >= source || stopped;
        });
    }

    // Ends the frames: waiters return at once and later waits do not hold. Final.
    void stop() {
        {
            const std::lock_guard lock(mutex);
            stopped = true;
        }
        changed.notify_all();
    }

    // True until stop(). The Wayland observer asks for feedback on every present while its frame sink is open.
    [[nodiscard]] bool accepting() const {
        const std::lock_guard lock(mutex);
        return !stopped;
    }

private:
    mutable std::mutex mutex;
    std::condition_variable changed;
    uint64_t context{};
    uint64_t shown{};
    bool stopped{};
};

}

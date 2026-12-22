// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
// Partly ported from lsfg-vk and MAKO. Their copyright notices are in COPYRIGHT.md.
// Read the Rust test's event stream and emit one pair of timestamps for
// every scheduling attempt. No wall clock, driver, or production linkage.
#include "swapchain/real_frame_pacer.hpp"

#include <iostream>
#include <string>

using Timeline = fgvk::layer::OrderedPresentTimeline;
using namespace std::chrono;

static Timeline::TimePoint timePoint(uint64_t ns) {
    return Timeline::TimePoint{nanoseconds{ns}};
}

int main() {
    Timeline timeline;
    fgvk::layer::RealFramePacer source;
    std::optional<Timeline::Slot> slot;
    std::string event;
    while (std::cin >> event) {
        uint64_t a{}, b{}, c{};
        if (event == "reset") {
            timeline = {};
            slot.reset();
            source.reset();
        } else if (event == "cap") {
            std::string rate;
            bool preserve{};
            std::cin >> a >> rate >> preserve;
            const auto target = source.schedule(timePoint(a), std::stod(rate), preserve);
            std::cout << target.time_since_epoch().count() << ' '
                      << source.lastLateness().count() << '\n';
        } else if (event == "source") {
            std::cin >> a >> b;
            timeline.observeSourceBatch(timePoint(a), b);
        } else if (event == "schedule") {
            std::string output, refresh;
            bool enabled{};
            int64_t deadline{};
            std::cin >> a >> output >> refresh >> b >> enabled >> deadline;
            slot = timeline.schedule(timePoint(a), std::stod(output), std::stod(refresh),
                b, enabled, deadline < 0 ? std::nullopt : std::optional{timePoint(deadline)});
            if (slot)
                std::cout << slot->submitAt.time_since_epoch().count() << ' '
                          << slot->presentAt.time_since_epoch().count() << '\n';
            else
                std::cout << "invalid\n";
        } else if (event == "staged" || event == "legacy") {
            std::cin >> a >> b;
            if (!slot)
                return 1;
            if (event == "staged")
                timeline.submittedTiming(a, slot->presentAt, timePoint(b));
            else
                timeline.submitted(static_cast<uint32_t>(a), slot->presentAt, timePoint(b));
        } else if (event == "queue") {
            std::cin >> a >> b >> c;
            timeline.feedbackTiming(a, timePoint(b), timePoint(c));
        } else if (event == "latch") {
            int64_t margin{};
            std::cin >> a >> b >> c >> margin;
            timeline.feedback(static_cast<uint32_t>(a), timePoint(b), timePoint(c), nanoseconds{margin});
        } else if (event == "invalidate") {
            timeline.invalidateReadiness();
        } else if (event == "disconnect") {
            timeline.useUnobservedTiming();
        } else {
            return 2;
        }
        if (!std::cin)
            return 3;
    }
}

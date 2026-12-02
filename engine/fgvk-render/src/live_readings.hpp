/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "present_diagnostics.hpp"

#include <array>
#include <chrono>
#include <deque>
#include <optional>
#include <ostream>

namespace fgvk::layer::present_records {

// Owned by the recorder writer. One terminal Wayland callback carries both timestamps.
class LiveLatency {
public:
    using Clock = present_diagnostics::Clock;

    void setMode(uint64_t context, uint64_t firstSource, size_t multiplier) {
        if (this->multiplier != multiplier) {
            session = {};
            recent = {};
            samples.clear();
        }
        this->multiplier = multiplier;
        this->context = context;
        this->firstSource = firstSource;
    }

    void observe(const present_diagnostics::WaylandSample& sample, Clock::time_point now) {
        if (sample.event != present_diagnostics::WaylandEvent::Presented ||
            !multiplier.has_value() || sample.context != context || sample.source < firstSource ||
            !sample.presentationNow || sample.presented < sample.presentationNow)
            return;
        expire(now);
        if (samples.size() == 32768) popOldest();
        const double ms = static_cast<double>(sample.presented - sample.presentationNow) / 1e6;
        auto& total = session[sample.generated];
        total.sum += ms;
        ++total.count;
        auto& rolling = recent[sample.generated];
        rolling.sum += ms;
        ++rolling.count;
        samples.push_back({now, ms, sample.generated});
    }

    void write(std::ostream& out, Clock::time_point now) {
        expire(now);
        out << "fgvk-live-latency version=1";
        for (const bool generated : {false, true}) {
            out << (generated ? " generated" : " real");
            for (const auto& aggregate : {session[generated], recent[generated]}) {
                out << ' ';
                if (aggregate.count) out << aggregate.sum / static_cast<double>(aggregate.count);
                else out << '-';
            }
        }
        out << '\n';
    }

private:
    struct Mean {
        double sum{};
        uint64_t count{};
    };
    struct Sample {
        Clock::time_point at;
        double ms;
        bool generated;
    };

    void expire(Clock::time_point now) {
        while (!samples.empty() && now - samples.front().at >= std::chrono::seconds(5))
            popOldest();
    }

    void popOldest() {
        const auto sample = samples.front();
        samples.pop_front();
        auto& rolling = recent[sample.generated];
        --rolling.count;
        rolling.sum = rolling.count ? rolling.sum - sample.ms : 0.0;
    }

    std::optional<size_t> multiplier;
    uint64_t context{}, firstSource{};
    std::array<Mean, 2> session{}, recent{};
    std::deque<Sample> samples;
};

}

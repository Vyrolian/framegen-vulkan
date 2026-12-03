/* SPDX-License-Identifier: GPL-3.0-or-later */

#pragma once

#include "present_diagnostics.hpp"

#include <array>
#include <chrono>
#include <deque>
#include <optional>
#include <ostream>

namespace fgvk::layer::present_records {

// Owned by the recorder writer. The app's Reflex ID joins its simulation marker
// to the source ordinal carried by each of its real and generated outputs.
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

    void startSimulation(VkSwapchainKHR swapchain, uint64_t id, uint64_t start) {
        auto& slot = markers[id % markers.size()];
        if (slot.swapchain == swapchain && slot.id == id) {
            if (slot.at != start) slot.at = 0;
        } else {
            slot = {swapchain, id, start};
        }
    }

    void startSource(VkSwapchainKHR swapchain, uint64_t context, uint64_t source,
            uint64_t reflexId, uint64_t entered) {
        if (!multiplier.has_value() || context != this->context || source < firstSource)
            return;
        uint64_t simulation{};
        auto& slot = markers[reflexId % markers.size()];
        if (reflexId && slot.swapchain == swapchain && slot.id == reflexId) {
            if (slot.at <= entered) simulation = slot.at;
            slot = {};
        }
        sources[source % sources.size()] = {context, source, entered, simulation};
    }

    void observe(const present_diagnostics::WaylandSample& sample, Clock::time_point now) {
        if (sample.event != present_diagnostics::WaylandEvent::Presented ||
            sample.context != context || sample.source < firstSource ||
            !sample.presentationNow || sample.presented < sample.presentationNow)
            return;
        const auto& source = sources[sample.source % sources.size()];
        if (source.context != sample.context || source.ordinal != sample.source ||
            !source.entered || source.entered > sample.requested)
            return;

        // presentationNow and presented share the compositor clock. Bridge the two
        // clocks at the midpoint of the host interval that brackets presentationNow.
        const double toScreen = static_cast<double>(sample.presented - sample.presentationNow) +
            static_cast<double>(sample.calibrationSpan) / 2.0;
        expire(now);
        add(now, AppPresent + sample.generated, toScreen + static_cast<double>(sample.requested - source.entered));
        if (source.simulation)
            add(now, Simulation + sample.generated, toScreen + static_cast<double>(sample.requested - source.simulation));
    }

    void write(std::ostream& out, Clock::time_point now) {
        expire(now);
        writeLine(out, "simulation", Simulation);
        writeLine(out, "application", AppPresent);
    }

private:
    static constexpr size_t Simulation = 0;
    static constexpr size_t AppPresent = 2;
    static constexpr size_t History = 256;
    static constexpr size_t RollingLimit = 32768;

    struct Marker {
        VkSwapchainKHR swapchain{};
        uint64_t id{}, at{};
    };
    struct Source {
        uint64_t context{}, ordinal{}, entered{}, simulation{};
    };
    struct Mean {
        double sum{};
        uint64_t count{};
    };
    struct Sample {
        Clock::time_point at;
        double ms;
        size_t series;
    };

    void add(Clock::time_point now, size_t series, double ns) {
        if (samples.size() == RollingLimit) popOldest();
        const double ms = ns / 1e6;
        auto& total = session[series];
        total.sum += ms;
        ++total.count;
        auto& rolling = recent[series];
        rolling.sum += ms;
        ++rolling.count;
        samples.push_back({now, ms, series});
    }

    void writeLine(std::ostream& out, std::string_view name, size_t start) const {
        out << "fgvk-live-latency version=2 " << name;
        for (const bool generated : {false, true}) {
            out << (generated ? " generated" : " real");
            const size_t series = start + generated;
            for (const auto& aggregate : {session[series], recent[series]}) {
                out << ' ';
                if (aggregate.count) out << aggregate.sum / static_cast<double>(aggregate.count);
                else out << '-';
            }
        }
        out << '\n';
    }

    void expire(Clock::time_point now) {
        while (!samples.empty() && now - samples.front().at >= std::chrono::seconds(5))
            popOldest();
    }

    void popOldest() {
        const auto sample = samples.front();
        samples.pop_front();
        auto& rolling = recent[sample.series];
        --rolling.count;
        rolling.sum = rolling.count ? rolling.sum - sample.ms : 0.0;
    }

    std::optional<size_t> multiplier;
    uint64_t context{}, firstSource{};
    std::array<Marker, History> markers{};
    std::array<Source, History> sources{};
    std::array<Mean, 4> session{}, recent{};
    std::deque<Sample> samples;
};

}

/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include <cstdint>
#include <cstdlib>
#include <map>
#include <span>
#include <string_view>
#include <vector>

#include <vulkan/vulkan_core.h>

namespace fgvk::layer {

// A source copy that the application's queue has not finished. hostAcquire is the application's acquire semaphore of that
// frame when the layer signalled it on the host, else null.
struct GpuStall {
    uint64_t context{};
    VkDevice device{};
    uint64_t source{};
    uint64_t value{};
    uint64_t reached{};
    int64_t ageNs{};
    VkSemaphore hostAcquire{};
};

// A copy this old is stuck once two polls in a row see it, so recovery starts at most 2.5 s after the submit. VKD3D-Proton
// gives up on its own wait after 5 s.
constexpr int64_t gpuStallMinimumAgeNs = 1'500'000'000;
// How long a recovery attempt may take before it is reported as failed.
constexpr int64_t gpuStallGiveUpNs = 2'000'000'000;

struct GpuStallEvent {
    enum class Kind : uint8_t { Recover, Cleared, Failed };
    Kind kind{};
    GpuStall stall;
    // Time since the recovery attempt. Zero for Recover.
    int64_t sinceNs{};
};

// Decides once per poll what to do about the oldest stuck copy of each context. Pure: the caller polls the timelines,
// performs the recovery and logs. Each stuck copy gets one recovery attempt.
class GpuStallWatch {
public:
    [[nodiscard]] std::vector<GpuStallEvent> observe(const std::span<const GpuStall> stalls, const int64_t nowNs) {
        std::vector<GpuStallEvent> events;
        for (auto entry = tracked.begin(); entry != tracked.end();) {
            const GpuStall* current{};
            for (const auto& stall : stalls)
                if (stall.context == entry->first && stall.value == entry->second.stall.value) current = &stall;
            if (current) { ++entry; continue; }
            if (entry->second.attemptedNs)
                events.push_back({GpuStallEvent::Kind::Cleared, entry->second.stall, nowNs - entry->second.attemptedNs});
            entry = tracked.erase(entry);
        }
        for (const auto& stall : stalls) {
            const auto [entry, added] = tracked.try_emplace(stall.context, Tracked{.stall = stall});
            if (added) continue;
            auto& state = entry->second;
            if (!state.attemptedNs) {
                state.attemptedNs = nowNs;
                events.push_back({GpuStallEvent::Kind::Recover, stall, 0});
            } else if (!state.failed && nowNs - state.attemptedNs >= gpuStallGiveUpNs) {
                state.failed = true;
                events.push_back({GpuStallEvent::Kind::Failed, stall, nowNs - state.attemptedNs});
            }
        }
        return events;
    }

private:
    struct Tracked {
        GpuStall stall;
        int64_t attemptedNs{};
        bool failed{};
    };
    std::map<uint64_t, Tracked> tracked;
};

// FGVK_HOST_ACQUIRE=0 sends every emulated acquire signal through the private queue. Any other value keeps the host signal.
[[nodiscard]] constexpr bool parseHostAcquireSwitch(const char* value) noexcept {
    return !(value && std::string_view(value) == "0");
}
[[nodiscard]] inline bool hostAcquireRequested() noexcept {
    static const bool requested = parseHostAcquireSwitch(std::getenv("FGVK_HOST_ACQUIRE"));
    return requested;
}

}

/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "swapchain/present_feedback_probe.hpp"

#include <cstdint>
#include <cstdlib>
#include <iostream>
#include <optional>

using namespace fgvk::layer;

namespace {
using Probe = PresentFeedbackProbe;

void expect(bool value, const char* message) {
    if (!value) { std::cerr << "FAIL: " << message << '\n'; std::exit(1); }
}

void ineligibleNeverPolls() {
    Probe probe;
    probe.configure(false);
    expect(!probe.observeApplicationId(std::nullopt) && !probe.observeApplicationId(7),
        "an ineligible probe stopped on an application ID");
    for (int i = 0; i < 8; ++i) {
        expect(!probe.pollTarget().has_value(), "an ineligible probe offered a poll");
        expect(!probe.pollResult(static_cast<uint64_t>(i), Probe::PollResult::Success),
            "an ineligible probe confirmed");
    }
    expect(!probe.confirmed() && probe.successes() == 0,
        "an ineligible probe changed its state");
}

void lateFirstId() {
    Probe probe;
    probe.configure(true);
    for (int i = 0; i < 10; ++i) {
        expect(!probe.observeApplicationId(i % 2 ? std::optional<uint64_t>{0} : std::nullopt) &&
            !probe.pollTarget() && !probe.confirmed(), "a missing or zero ID supplied feedback");
    }
    expect(probe.observeApplicationId(1, true), "a late first application ID was lost");
    expect(!probe.observeApplicationId(2, true) && !probe.pollTarget(), "a late ID was polled too soon");
    probe.observeApplicationId(std::nullopt);
    expect(probe.pollTarget() == 1 && probe.pollTargetIsId2(), "a late first ID did not resolve");
    probe.observeApplicationId(std::nullopt);
    expect(probe.pollTarget() == 2 && probe.pollTargetIsId2(), "the second ID did not resolve");
}

void successAdvancesPollAndTimeoutDoesNot() {
    Probe probe;
    probe.configure(true);
    for (uint64_t id = 1; id <= 3; ++id) probe.observeApplicationId(id);
    expect(probe.pollTarget() == std::optional<uint64_t>{1}, "the first poll target is wrong");
    expect(!probe.pollResult(1, Probe::PollResult::Success), "one success confirmed the probe");
    expect(probe.successes() == 1, "a success was not counted");
    expect(!probe.pollTarget().has_value(), "a polled target was offered again");

    probe.observeApplicationId(4);
    expect(probe.pollTarget() == std::optional<uint64_t>{2}, "success did not advance the target");
    expect(!probe.pollResult(2, Probe::PollResult::Timeout), "a timeout reported confirmation");
    expect(probe.successes() == 1, "a timeout changed the success count");
    expect(probe.pollTarget() == std::optional<uint64_t>{2},
        "a timeout did not leave the same target pending");
}

void configureResets() {
    Probe probe;
    probe.configure(true);
    for (uint64_t id = 1; id <= 7; ++id) {
        probe.observeApplicationId(id);
        if (const auto target = probe.pollTarget())
            expect(probe.pollResult(*target, Probe::PollResult::Success) == (id == 6),
                "the probe should confirm only once");
    }
    expect(probe.confirmed() && probe.successes() == 5, "the probe setup did not confirm");
    probe.configure(true);
    expect(!probe.confirmed() && probe.successes() == 0 && !probe.pollTarget(),
        "configure kept confirmation or a poll target");
    expect(probe.observeApplicationId(1), "configure did not reset the previous IDs");
    probe.configure(false);
    expect(!probe.observeApplicationId(2) && !probe.pollTarget(), "configure(false) did not disable polling");
}

void applicationIdsFollowAndConfirm() {
    Probe probe;
    probe.configure(true);
    static_assert(Probe::confirmationPolls == 4);
    expect(probe.observeApplicationId(1), "the first application ID did not start following");
    for (uint64_t present = 2; present <= 6; ++present) {
        expect(!probe.observeApplicationId(present), "a following probe reported a second stop");
        const auto target = probe.pollTarget();
        if (present < 3) {
            expect(!target.has_value(), "a poll was offered before two presents had passed");
            continue;
        }
        expect(target == std::optional<uint64_t>{present - 2},
            "the poll target was not the application ID two presents back");
        expect(probe.pollResult(*target, Probe::PollResult::Success) == (present == 6),
            "confirmation did not come with the fourth application poll");
    }
    expect(probe.confirmed() && probe.successes() == 4, "the followed probe was not confirmed");
    expect(!probe.pollTarget().has_value(), "a polled application ID was offered again");
}

void followedFlavourFollowsTheTargetPresent() {
    Probe probe;
    probe.configure(true);
    expect(probe.observeApplicationId(10, true), "the first VkPresentId2KHR did not start following");
    probe.observeApplicationId(11, false);
    probe.observeApplicationId(12, false);
    expect(probe.pollTarget() == std::optional<uint64_t>{10} && probe.pollTargetIsId2(),
        "the target two presents back lost its VkPresentId2KHR flavour");
    probe.observeApplicationId(13, false);
    expect(probe.pollTarget() == std::optional<uint64_t>{11} && !probe.pollTargetIsId2(),
        "the target two presents back kept the wrong flavour");
}

void followedZeroIdsAreNotTargets() {
    Probe probe;
    probe.configure(true);
    expect(probe.observeApplicationId(1), "the first application ID did not start following");
    expect(!probe.observeApplicationId(0) && !probe.pollTarget().has_value(),
        "a zero application ID was offered as a poll target");
    expect(!probe.observeApplicationId(std::nullopt) && probe.pollTarget() == std::optional<uint64_t>{1},
        "the ID two presents back was lost when the next present had no ID");
    expect(!probe.pollResult(1, Probe::PollResult::Success) && probe.successes() == 1,
        "the followed poll was not counted");
    expect(!probe.observeApplicationId(std::nullopt) && !probe.pollTarget().has_value(),
        "a zero application ID was offered as a poll target after the first was polled");
}

void errorDoesNotFollow() {
    // An error while following ends the followed polls and revokes confirmation.
    Probe followed;
    followed.configure(true);
    for (uint64_t present = 1; present <= 6; ++present) {
        followed.observeApplicationId(present);
        if (const auto target = followed.pollTarget())
            followed.pollResult(*target, Probe::PollResult::Success);
    }
    expect(followed.confirmed(), "the followed probe was not confirmed before the error");
    followed.observeApplicationId(7);
    expect(!followed.pollResult(5, Probe::PollResult::Error) && !followed.confirmed() &&
            !followed.pollTarget() && !followed.observeApplicationId(10) &&
            !followed.pollResult(6, Probe::PollResult::Success) && followed.successes() == 0,
        "a followed poll error kept the probe confirmed or polling");
}
}

int main() {
    ineligibleNeverPolls();
    lateFirstId();
    successAdvancesPollAndTimeoutDoesNot();
    configureResets();
    applicationIdsFollowAndConfirm();
    followedFlavourFollowsTheTargetPresent();
    followedZeroIdsAreNotTargets();
    errorDoesNotFollow();
    std::cout << "present feedback probe tests passed\n";
    return 0;
}

/* SPDX-License-Identifier: GPL-3.0-or-later */
#pragma once

#include <array>
#include <cstdint>
#include <optional>

namespace fgvk::layer {

// Only follow application IDs. Even after many presents with no ID an application
// may start at 1. Inserting a private ID would put its next present out of order.
// The caller issues timeout-zero polls for the real from two presents ago.
class PresentFeedbackProbe {
public:
    enum class PollResult { Success, Timeout, Error };
    static constexpr uint32_t confirmationPolls = 4;

    // Sets eligibility and resets all other state.
    void configure(bool eligible) {
        *this = PresentFeedbackProbe{};
        this->eligible = eligible;
    }

    [[nodiscard]] bool confirmed() const { return this->successCount >= confirmationPolls; }
    [[nodiscard]] uint32_t successes() const { return this->successCount; }

    // Returns true only for the first nonzero application ID. Missing IDs
    // still count as presents when choosing which earlier real to poll.
    bool observeApplicationId(std::optional<uint64_t> applicationId, bool id2 = false) {
        if (!this->eligible) return false;
        const Recorded current{applicationId.value_or(0), id2};
        const bool first = !this->following && current.id != 0;
        if (first) this->following = true;
        if (this->following) {
            this->recent[0] = this->recent[1];
            this->recent[1] = this->recent[2];
            this->recent[2] = current;
        }
        return first;
    }

    [[nodiscard]] std::optional<uint64_t> pollTarget() const {
        const uint64_t target = this->recent[0].id;
        if (!this->eligible || target <= this->lastPolledSuccess)
            return std::nullopt;
        return target;
    }
    // True when pollTarget is an application ID that came from VkPresentId2KHR.
    [[nodiscard]] bool pollTargetIsId2() const {
        return this->eligible && this->recent[0].id2;
    }

    // A timeout leaves the target pending. An error stops polling and revokes confirmation.
    // Return true only when this success first reaches confirmationPolls.
    bool pollResult(uint64_t id, PollResult result) {
        if (!this->eligible || !this->following)
            return false;
        switch (result) {
            case PollResult::Success: {
                const bool first = this->successCount < confirmationPolls;
                if (this->successCount != UINT32_MAX)
                    ++this->successCount;
                this->lastPolledSuccess = id;
                return first && this->successCount >= confirmationPolls;
            }
            case PollResult::Error:
                this->eligible = false;
                this->successCount = 0;
                return false;
            case PollResult::Timeout:
                return false;
        }
        return false;
    }

private:
    struct Recorded {
        uint64_t id{};
        bool id2{};
    };
    bool eligible{};
    bool following{};
    uint64_t lastPolledSuccess{};
    uint32_t successCount{};
    // While following: the application IDs of the last three presents, oldest first.
    std::array<Recorded, 3> recent{};
};

}

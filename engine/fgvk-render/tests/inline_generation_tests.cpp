/* SPDX-License-Identifier: GPL-3.0-or-later */

// FI-default: the FGVK_FG_INLINE parse, where only the exact value "0" turns the attached path off.
// FI1: pure helpers of the attached (same-device) generation path: the submit order of the source copy, the release
// value of a batch scheduled after its copy, and where a failed schedule presents from.
// The call-side hold check and the predecessor signal each output waits on.

#include "swapchain/inline_generation.hpp"
#include "swapchain/private_present_queue.hpp"
#include <fgvk-common/vulkan/vulkan.hpp>

#include <array>
#include <cstddef>
#include <cstdint>
#include <exception>
#include <iostream>
#include <stdexcept>
#include <string>
#include <thread>

namespace {
    using fgvk::layer::ScheduleFailureRoute;

    void require(const bool condition, const std::string& message) {
        if (!condition)
            throw std::runtime_error(message);
    }

    // FI-default: unset (null), empty and every value other than "0" attach. Only "0" exactly turns the switch off.
    void testSwitchParse() {
        using fgvk::layer::parseInlineGenerationSwitch;
        static_assert(parseInlineGenerationSwitch(nullptr), "the switch parse must be usable in constant expressions");
        static_assert(!parseInlineGenerationSwitch("0"), "the switch parse must be usable in constant expressions");
        require(parseInlineGenerationSwitch(nullptr), "an unset FGVK_FG_INLINE must attach by default");
        require(parseInlineGenerationSwitch(""), "an empty FGVK_FG_INLINE must attach");
        require(parseInlineGenerationSwitch("1"), "FGVK_FG_INLINE=1 must attach");
        require(!parseInlineGenerationSwitch("0"), "FGVK_FG_INLINE=0 must turn the attached path off");
        require(parseInlineGenerationSwitch("00"), "only the exact value 0 turns the attached path off, not 00");
        require(parseInlineGenerationSwitch("yes"), "an unrecognised FGVK_FG_INLINE value must attach");
    }

    void testSubmitOrder() {
        require(fgvk::layer::sourceCopyPrecedesSchedule(true),
            "an attached source copy must be submitted before its batch");
        require(!fgvk::layer::sourceCopyPrecedesSchedule(false),
            "a detached source copy must keep its existing order after the batch");
    }

    void testPresentQueueScope() {
        using vk::PresentQueueScope;
        const auto device = reinterpret_cast<VkDevice>(uintptr_t{1});
        const auto otherDevice = reinterpret_cast<VkDevice>(uintptr_t{2});
        const auto replayQueue = reinterpret_cast<VkQueue>(uintptr_t{3});
        const auto presentQueue = reinterpret_cast<VkQueue>(uintptr_t{4});
        constexpr uint32_t family = 2;
        const auto select = [&] { return PresentQueueScope::queueFor(device, family, replayQueue); };
        require(select() == replayQueue, "work outside a present uses its default queue");
        {
            const PresentQueueScope scope(device, family, presentQueue);
            require(select() == presentQueue, "present-time work must use the exact caller queue");
            require(PresentQueueScope::queueFor(otherDevice, family, replayQueue) == replayQueue,
                "a detached backend must keep its own queue");
            require(PresentQueueScope::queueFor(device, family + 1, replayQueue) == replayQueue,
                "a command pool must keep its own queue family");
            VkQueue workerQueue = VK_NULL_HANDLE;
            std::thread worker([&] { workerQueue = select(); });
            worker.join();
            require(workerQueue == replayQueue, "the present scope must stay on the calling thread");
            {
                const PresentQueueScope nested(device, family, replayQueue);
                require(select() == replayQueue, "a nested present must use its own caller queue");
            }
            require(select() == presentQueue, "a nested present must restore the outer scope");
        }
        require(select() == replayQueue, "returning from present must clear the scope");
    }

    void testAmdComputeReservation() {
        using namespace fgvk::layer;
        std::array<VkQueueFamilyProperties, 4> hardware{};
        hardware[0] = {.queueFlags = VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT,
            .queueCount = 1, .timestampValidBits = 64};
        hardware[1] = {.queueFlags = VK_QUEUE_TRANSFER_BIT, .queueCount = 2};
        hardware[2] = {.queueFlags = VK_QUEUE_COMPUTE_BIT, .queueCount = 4, .timestampValidBits = 64};
        hardware[3] = hardware[2];
        auto visible = hardware;
        reserveAmdOutputQueue(0x1002, 4, static_cast<VkQueueFamilyProperties*>(nullptr));
        reserveAmdOutputQueue(0x10de, 4, visible.data());
        reserveAmdOutputQueue(0x1002, 2, visible.data());
        require(visible[2].queueCount == 4, "foreign or truncated query changed AMD output capacity");
        reserveAmdOutputQueue(0x1002, 4, visible.data());
        require(visible[0].queueCount == 1 && visible[1].queueCount == 2 &&
            visible[2].queueCount == 3 && visible[3].queueCount == 4, "expected exactly one reserved queue");
        std::array<VkQueueFamilyProperties2, 4> extended{};
        for (size_t i = 0; i < extended.size(); ++i)
            extended[i] = {.sType = VK_STRUCTURE_TYPE_QUEUE_FAMILY_PROPERTIES_2,
                .pNext = &hardware[i], .queueFamilyProperties = hardware[i]};
        reserveAmdOutputQueue(0x1002, 3, extended.data());
        require(extended[2].queueFamilyProperties.queueCount == 3 && extended[2].pNext == &hardware[2] &&
            extended[2].sType == VK_STRUCTURE_TYPE_QUEUE_FAMILY_PROPERTIES_2, "properties2 reservation changed chain");

        const float priorities[]{1.f, .75f, .5f};
        const VkDeviceQueueCreateInfo app{.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
            .queueFamilyIndex = 2, .queueCount = visible[2].queueCount, .pQueuePriorities = priorities};
        VkDeviceCreateInfo device{.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
            .queueCreateInfoCount = 1, .pQueueCreateInfos = &app};
        const PrivatePresentQueueRequest worker(device, hardware, outputFamily(hardware, device));
        worker.apply(device);
        require(worker.index == 3 && device.pQueueCreateInfos->queueCount == 4 && app.queueCount == 3 &&
            device.pQueueCreateInfos->pQueuePriorities[2] == .5f, "worker took an application queue");

        const auto unchanged = [&](uint32_t graphicsCount, uint32_t graphicsBits,
                                   uint32_t computeCount, uint32_t computeBits) {
            auto other = hardware;
            other[0].queueCount = graphicsCount;
            other[0].timestampValidBits = graphicsBits;
            other[2].queueCount = computeCount;
            other[2].timestampValidBits = other[3].timestampValidBits = computeBits;
            reserveAmdOutputQueue(0x1002, 4, other.data());
            return other[2].queueCount == computeCount && other[3].queueCount == 4;
        };
        require(unchanged(2, 64, 4, 64), "reserved compute despite spare graphics capacity");
        require(unchanged(1, 64, 1, 64), "hid the only compute queue");
        require(unchanged(1, 0, 4, 64) && unchanged(1, 64, 4, 0), "reserved without timestamps");
    }

    void testPresentFamilyRoute() {
        using namespace fgvk::layer;
        std::array<VkQueueFamilyProperties, 3> families{};
        families[0].queueFlags = VK_QUEUE_GRAPHICS_BIT | VK_QUEUE_COMPUTE_BIT;
        families[0].queueCount = 1;
        families[0].timestampValidBits = 64;
        families[1].queueFlags = VK_QUEUE_COMPUTE_BIT;
        families[1].queueCount = 2;
        families[1].timestampValidBits = 64;
        VkDeviceQueueCreateInfo requested{.sType = VK_STRUCTURE_TYPE_DEVICE_QUEUE_CREATE_INFO,
            .queueFamilyIndex = 1, .queueCount = 1};
        const VkDeviceCreateInfo device{.sType = VK_STRUCTURE_TYPE_DEVICE_CREATE_INFO,
            .queueCreateInfoCount = 1, .pQueueCreateInfos = &requested};
        require(outputFamily(families, device) == 1, "single graphics queue prevented compute output");
        requested.flags = VK_DEVICE_QUEUE_CREATE_PROTECTED_BIT;
        require(!outputFamily(families, device), "reserved a protected compute queue");
        requested.flags = 0;
        requested.queueCount = 2;
        require(!outputFamily(families, device), "reserved an application compute queue");
        OutputSharing sharing;
        VkSwapchainCreateInfoKHR app{.sType = VK_STRUCTURE_TYPE_SWAPCHAIN_CREATE_INFO_KHR};
        auto lower = app;
        sharing.add(0);
        sharing.add(1);
        sharing.add(1);
        sharing.apply(lower);
        require(lower.imageSharingMode == VK_SHARING_MODE_CONCURRENT && lower.queueFamilyIndexCount == 2 &&
            lower.pQueueFamilyIndices[0] == 0 && lower.pQueueFamilyIndices[1] == 1 &&
            app.imageSharingMode == VK_SHARING_MODE_EXCLUSIVE, "output sharing damaged the application request");
        const std::array queues{IncompatiblePresentQueue{1, 0}};
        const std::array shared{0u, 1u};
        const std::array rendererOnly{0u, 2u};
        const auto bothSupport = [](uint32_t) -> std::optional<bool> { return true; };
        const auto alternateOnly = [](uint32_t family) -> std::optional<bool> { return family == 1; };
        const auto queryFailed = [](uint32_t) -> std::optional<bool> { return std::nullopt; };
        require(selectPresentFamilyRoute(queues, shared, 0, true, bothSupport) == PresentFamilyRoute::Private,
            "concurrent images and a surface-supported private queue allow cross-family presentation");
        require(selectPresentFamilyRoute(queues, rendererOnly, 0, true, bothSupport) == PresentFamilyRoute::Caller,
            "queues outside the concurrent family list cannot present the images");
        require(selectPresentFamilyRoute(queues, shared, 0, true, alternateOnly) == PresentFamilyRoute::Native,
            "the private queue must support the surface");
        require(selectPresentFamilyRoute(queues, shared, 0, false, bothSupport) == PresentFamilyRoute::Native,
            "work must not be sent to another application queue");
        require(selectPresentFamilyRoute(queues, {}, 0, true, bothSupport) == PresentFamilyRoute::Native,
            "exclusive images need an ownership transfer");
        require(selectPresentFamilyRoute(queues, shared, 0, true, queryFailed) == PresentFamilyRoute::Native,
            "a failed surface query cannot establish queue compatibility");
        const std::array protectedQueue{IncompatiblePresentQueue{1, VK_DEVICE_QUEUE_CREATE_PROTECTED_BIT}};
        require(selectPresentFamilyRoute(protectedQueue, shared, 0, true, bothSupport) == PresentFamilyRoute::Native,
            "the ordinary private queue cannot use protected images");
    }

    void testReleaseValue() {
        // A copy of value S advances the index to S + 1. A batch with G outputs then signals S + 1 .. S + G, and its
        // source is released at S + G.
        for (uint64_t copy = 1; copy <= 9; ++copy) {
            for (size_t outputs = 1; outputs <= 4; ++outputs) {
                const uint64_t release = fgvk::layer::attachedSourceReleaseValue(copy + 1, outputs);
                require(release == copy + outputs,
                    "the attached release value must be the copy's value plus the output count");
            }
        }
        require(fgvk::layer::attachedSourceReleaseValue(2, 1) == 2,
            "the first single-output attached batch must release at value 2");
    }

    void testFailureRoutes() {
        require(fgvk::layer::scheduleFailureRoute(true, false) == ScheduleFailureRoute::PostCopyOriginal,
            "an attached failure without preacquired images must present through the post-copy semaphore");
        require(fgvk::layer::scheduleFailureRoute(true, true) == ScheduleFailureRoute::PostCopyRetirement,
            "an attached failure with preacquired images must retire them through the post-copy semaphore");
        require(fgvk::layer::scheduleFailureRoute(false, false) == ScheduleFailureRoute::NativeOnly,
            "a detached failure without preacquired images must stay native");
        require(fgvk::layer::scheduleFailureRoute(false, true) == ScheduleFailureRoute::NativeWithRetirement,
            "a detached failure with preacquired images must keep its retirement route");
        for (const bool preacquired : {false, true}) {
            const auto route = fgvk::layer::scheduleFailureRoute(true, preacquired);
            require(route == ScheduleFailureRoute::PostCopyOriginal || route == ScheduleFailureRoute::PostCopyRetirement,
                "an attached failure must never re-wait the application's wait semaphores");
        }
    }

    // FI4: each output waits what its predecessor signalled. A worker copy is followed by a copied signal, a direct or
    // present-thread copy by the post-copy chain, and the first output waits nothing.
    void testChainSignalBefore() {
        using namespace fgvk::layer;
        require(chainSignalBefore(true, false) == ChainSignal::None && chainSignalBefore(true, true) == ChainSignal::None,
            "the first output must wait no predecessor");
        require(chainSignalBefore(false, true) == ChainSignal::Copied,
            "an output after a worker copy must wait that copy's copied signal");
        require(chainSignalBefore(false, false) == ChainSignal::PostCopy,
            "an output after a direct or present-thread copy must wait the post-copy chain");
    }

    // FI2 rule 2: one more output may be held when the outputs already held, plus this one, stay within the budget.
    void testCallHoldFits() {
        require(fgvk::layer::inlineCallHoldFits(0, 1), "one output must fit a budget of one");
        require(!fgvk::layer::inlineCallHoldFits(1, 1), "a second output must not fit a budget of one");
        require(fgvk::layer::inlineCallHoldFits(1, 2), "a second output must fit a budget of two");
        require(!fgvk::layer::inlineCallHoldFits(2, 2), "a third output must not fit a budget of two");
        require(fgvk::layer::inlineCallHoldFits(3, 4), "a fourth output must fit a budget of four");
        require(!fgvk::layer::inlineCallHoldFits(4, 4), "a fifth output must not fit a budget of four");
        require(!fgvk::layer::inlineCallHoldFits(0, 0), "no output may be held with a zero budget");
    }
}

// FP1: each generated attempt has one reason, in the order budget, lock, acquire.
void testGeneratedClassification() {
    using namespace fgvk::layer;
    require(classifyGeneratedAttempt(true, false, true, false) == InlineCallOutcome::Call,
        "an acquired generated output was not served at the call");
    require(classifyGeneratedAttempt(false, false, false, true) == InlineCallOutcome::Budget,
        "a budget refusal was not classified as budget");
    require(classifyGeneratedAttempt(false, true, false, false) == InlineCallOutcome::Budget,
        "a budget refusal must win over a busy queue");
    require(classifyGeneratedAttempt(true, true, false, false) == InlineCallOutcome::Lock,
        "a busy queue was not classified as lock");
    require(classifyGeneratedAttempt(true, false, false, true) == InlineCallOutcome::Acquire,
        "a not-ready lower acquire was not classified as acquire");
    require(classifyGeneratedAttempt(true, false, false, false) == InlineCallOutcome::Other,
        "a driver error was not classified as other");
}

// FP1: each real attempt has one reason. A cascade is an output that was never attempted, and an error (a refusal, a
// consumed copy that failed) is other.
void testRealClassification() {
    using namespace fgvk::layer;
    require(classifyRealAttempt(false, true, false, CallCopyStatus::Done) == InlineCallOutcome::Cascade,
        "a real whose generated output fell back was not a cascade");
    require(classifyRealAttempt(true, false, false, CallCopyStatus::NotReady) == InlineCallOutcome::Budget,
        "an over-budget real was not classified as budget");
    require(classifyRealAttempt(true, true, true, CallCopyStatus::NotReady) == InlineCallOutcome::Lock,
        "a busy queue for a real was not classified as lock");
    require(classifyRealAttempt(true, true, false, CallCopyStatus::NotReady) == InlineCallOutcome::Acquire,
        "a not-ready lower image for a real was not classified as acquire");
    require(classifyRealAttempt(true, true, false, CallCopyStatus::Done) == InlineCallOutcome::Call,
        "a copied real was not served at the call");
    require(classifyRealAttempt(true, true, false, CallCopyStatus::Error) == InlineCallOutcome::Other,
        "a call copy error was not classified as other");
}

// FP1: a fallback counts under its reason, and an output that was never attempted counts as other.
void testFallbackReason() {
    using namespace fgvk::layer;
    require(inlineCallFallbackReason(InlineCallOutcome::None) == InlineCallOutcome::Other,
        "an output never attempted must count as other");
    require(inlineCallFallbackReason(InlineCallOutcome::Lock) == InlineCallOutcome::Lock,
        "a lock fallback changed its reason");
    require(inlineCallServed(InlineCallOutcome::Call) &&
            !inlineCallServed(InlineCallOutcome::Budget) && !inlineCallServed(InlineCallOutcome::None),
        "only call outputs are served");
}

int main() {
    try {
        testSwitchParse();
        testSubmitOrder();
        testPresentQueueScope();
        testAmdComputeReservation();
        testPresentFamilyRoute();
        testReleaseValue();
        testFailureRoutes();
        testChainSignalBefore();
        testCallHoldFits();
        testGeneratedClassification();
        testRealClassification();
        testFallbackReason();
    } catch (const std::exception& error) {
        std::cerr << "Inline generation test failed: " << error.what() << '\n';
        return 1;
    }
    std::cout << "inline generation tests passed\n";
    return 0;
}

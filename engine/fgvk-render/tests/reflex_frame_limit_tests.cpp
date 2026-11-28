/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "swapchain/reflex_fifo_hold.hpp"
#include "swapchain/reflex_frame_limit.hpp"

#include <chrono>
#include <cstdint>
#include <cstdlib>
#include <iostream>
#include <limits>
#include <string_view>
#include <thread>
#include <vector>

using namespace fgvk::layer;
using namespace std::chrono_literals;

namespace {
void expect(bool value, const char* message) {
    if (!value) { std::cerr << "FAIL: " << message << '\n'; std::exit(1); }
}

template<class T> T handle(uintptr_t value) { return reinterpret_cast<T>(value); }

const auto swapchain = handle<VkSwapchainKHR>(0x3000);

VkLatencySleepModeInfoNV request(const bool mode, const uint32_t intervalUs, const bool boost = false) {
    return VkLatencySleepModeInfoNV{
        .sType = VK_STRUCTURE_TYPE_LATENCY_SLEEP_MODE_INFO_NV,
        .pNext = nullptr,
        .lowLatencyMode = mode,
        .lowLatencyBoost = boost,
        .minimumIntervalUs = intervalUs,
    };
}

// The rule: the cap's interval is the least Reflex may hold, and only with Reflex on and frame generation on.
void intervalRule() {
    expect(reflexMinimumIntervalUs(request(false, 0), true, 60.0) == 0,
        "Reflex off raised the interval");
    expect(reflexMinimumIntervalUs(request(true, 0), false, 60.0) == 0,
        "frame generation off raised the interval");
    expect(reflexMinimumIntervalUs(request(true, 0), true, 0.0) == 0,
        "an absent cap raised the interval");
    expect(reflexMinimumIntervalUs(request(true, 0), true, 60.0) == 16667,
        "60 fps did not map to ceil(1e6 / 60) us");
    expect(reflexMinimumIntervalUs(request(true, 10000), true, 60.0) == 16667,
        "a shorter application interval was kept above the cap interval");
    expect(reflexMinimumIntervalUs(request(true, 20000), true, 60.0) == 20000,
        "a longer application interval was lowered to the cap interval");
    expect(reflexMinimumIntervalUs(request(true, 0), true, 48.0) == 20834,
        "48 fps did not map to ceil(1e6 / 48) us");
    expect(reflexMinimumIntervalUs(request(true, 0), true, 59.94) == 16684,
        "a refresh-derived cap did not round its interval up");
    expect(reflexMinimumIntervalUs(request(true, 7), true, std::numeric_limits<double>::infinity()) == 7,
        "an infinite cap changed the application interval");
    expect(reflexMinimumIntervalUs(request(true, 7), true, std::numeric_limits<double>::quiet_NaN()) == 7,
        "a NaN cap changed the application interval");
    expect(reflexMinimumIntervalUs(request(true, 0), true, 1e-9) == std::numeric_limits<uint32_t>::max(),
        "a vanishing cap did not saturate the interval");
}

struct Recorder {
    std::vector<ReflexFrameLimit::Forward> calls;
    VkResult result{VK_SUCCESS};

    auto send() {
        return [this](const ReflexFrameLimit::Forward& forward) {
            calls.push_back(forward);
            return result;
        };
    }
};

// Application requests and present-path observations on one swapchain, in the order a game makes them.
void forwardsOnlyChanges() {
    ReflexFrameLimit limit;
    Recorder driver;

    limit.observe(swapchain, true, 60.0, driver.send());
    expect(driver.calls.empty(), "a present before any Reflex request called the driver");

    limit.applicationRequest(swapchain, request(true, 0), driver.send());
    expect(driver.calls.size() == 1 && driver.calls.back().info.minimumIntervalUs == 16667 &&
            driver.calls.back().applicationIntervalUs == 0 &&
            driver.calls.back().previousIntervalUs == 0 &&
            std::string_view(driver.calls.back().reason) == "application",
        "the application request was not forwarded with the cap interval");

    limit.observe(swapchain, true, 60.0, driver.send());
    expect(driver.calls.size() == 1, "an unchanged interval reached the driver again");

    limit.observe(swapchain, true, 48.0, driver.send());
    expect(driver.calls.size() == 2 && driver.calls.back().info.minimumIntervalUs == 20834 &&
            driver.calls.back().previousIntervalUs == 16667 &&
            std::string_view(driver.calls.back().reason) == "cap",
        "a cap change did not re-send once with the new interval");

    limit.observe(swapchain, false, 48.0, driver.send());
    expect(driver.calls.size() == 3 && driver.calls.back().info.minimumIntervalUs == 0 &&
            std::string_view(driver.calls.back().reason) == "frame-generation",
        "frame generation off did not re-send the application's value");

    limit.observe(swapchain, false, 48.0, driver.send());
    expect(driver.calls.size() == 3, "a repeated frame-generation-off present called the driver");

    limit.applicationRequest(swapchain, request(false, 5000), driver.send());
    expect(driver.calls.size() == 4 && driver.calls.back().info.minimumIntervalUs == 5000,
        "a request with Reflex off was not forwarded unchanged");

    limit.observe(swapchain, true, 60.0, driver.send());
    expect(driver.calls.size() == 4, "Reflex off did not leave the interval alone at the cap");

    limit.applicationRequest(swapchain, request(true, 0, true), driver.send());
    expect(driver.calls.size() == 5 && driver.calls.back().info.minimumIntervalUs == 16667 &&
            driver.calls.back().info.lowLatencyBoost == VK_TRUE,
        "the boost flag was not forwarded with the cap interval");
}

// A re-send carries the stored request, never the application's pNext, which may already be gone.
void reSendDropsPNext() {
    ReflexFrameLimit limit;
    Recorder driver;
    const int extension = 0;
    auto withChain = request(true, 0);
    withChain.pNext = &extension;

    limit.applicationRequest(swapchain, withChain, driver.send());
    expect(driver.calls.size() == 1 && driver.calls.back().info.pNext == &extension,
        "the application request did not keep its own pNext");

    limit.observe(swapchain, true, 60.0, driver.send());
    expect(driver.calls.size() == 2 && driver.calls.back().info.pNext == nullptr &&
            driver.calls.back().info.minimumIntervalUs == 16667,
        "a re-send carried the application's pNext");
}

void driverResultIsReturned() {
    ReflexFrameLimit limit;
    Recorder driver;
    driver.result = VK_ERROR_EXTENSION_NOT_PRESENT;
    const auto result = limit.applicationRequest(swapchain, request(true, 0), driver.send());
    expect(result == VK_ERROR_EXTENSION_NOT_PRESENT,
        "the application request did not return the driver's result");
    expect(!limit.reflexLowLatency(), "a rejected Reflex-on request changed the accepted mode");
    limit.observe(swapchain, true, 60.0, driver.send());
    expect(driver.calls.size() == 1, "a rejected application request was replayed by the present path");
}

void nullRequestDisablesReflex() {
    ReflexFrameLimit limit;
    Recorder driver;
    limit.observe(swapchain, true, 60.0, driver.send());
    limit.applicationRequest(swapchain, request(true, 0, true), driver.send());
    const auto failed = limit.clearRequest([] { return VK_ERROR_UNKNOWN; });
    expect(failed == VK_ERROR_UNKNOWN && limit.reflexLowLatency(),
        "a rejected clear changed the accepted mode");

    const auto cleared = limit.clearRequest([] { return VK_SUCCESS; });
    expect(cleared == VK_SUCCESS && !limit.reflexLowLatency(),
        "a successful clear left Reflex on");
    limit.observe(swapchain, true, 48.0, driver.send());
    expect(driver.calls.size() == 1, "a cap change replayed the disabled Reflex request");

    limit.applicationRequest(swapchain, request(true, 0), driver.send());
    expect(driver.calls.size() == 2 && driver.calls.back().previousIntervalUs == 0 &&
            driver.calls.back().info.minimumIntervalUs == 20834,
        "re-enabling Reflex did not use the current cap and reset driver interval");
}

void failedCapUpdateIsNotApplied() {
    ReflexFrameLimit limit;
    Recorder driver;
    limit.applicationRequest(swapchain, request(true, 0), driver.send());
    driver.result = VK_ERROR_UNKNOWN;
    limit.observe(swapchain, true, 60.0, driver.send());
    driver.result = VK_SUCCESS;
    limit.observe(swapchain, true, 60.0, driver.send());
    expect(driver.calls.size() == 3 && driver.calls.back().previousIntervalUs == 0 &&
            driver.calls.back().info.minimumIntervalUs == 16667,
        "a rejected interval was cached as applied");
    limit.observe(swapchain, true, 60.0, driver.send());
    expect(driver.calls.size() == 3, "an accepted retry was sent again");
}

// The present path reads whether the last request asks for low latency mode. A present does not change it.
void lowLatencyStateFollowsTheLastRequest() {
    ReflexFrameLimit limit;
    Recorder driver;
    expect(!limit.reflexLowLatency(), "a swapchain with no Reflex request reported low latency");
    limit.applicationRequest(swapchain, request(true, 0), driver.send());
    expect(limit.reflexLowLatency(), "a Reflex-on request was not reported");
    limit.observe(swapchain, true, 60.0, driver.send());
    expect(limit.reflexLowLatency(), "a present changed the reported Reflex state");
    limit.applicationRequest(swapchain, request(false, 0), driver.send());
    expect(!limit.reflexLowLatency(), "a Reflex-off request was still reported as on");
    limit.applicationRequest(swapchain, request(true, 0), driver.send());
    expect(limit.reflexLowLatency(), "a second Reflex-on request was not reported");
}

// The application calls from another thread while presents observe the cap. Every driver call
// happens under the lock, so the final driver state matches the last decision.
void concurrentRequestsKeepDriverState() {
    ReflexFrameLimit limit;
    std::vector<uint32_t> driverIntervals;
    const auto send = [&](const ReflexFrameLimit::Forward& forward) {
        driverIntervals.push_back(forward.info.minimumIntervalUs);
        return VK_SUCCESS;
    };
    std::thread presenter([&] {
        for (int frame = 0; frame < 20000; ++frame)
            limit.observe(swapchain, true, frame % 2 ? 60.0 : 48.0, send);
    });
    for (int call = 0; call < 2000; ++call)
        limit.applicationRequest(swapchain, request(true, 0), send);
    presenter.join();
    limit.observe(swapchain, true, 60.0, send);
    expect(!driverIntervals.empty() && driverIntervals.back() == 16667,
        "the driver did not end on the final cap interval");
}

// TF3b: a recorded sleep matches only a wait on its own semaphore at its value or later, and a later sleep replaces it.
std::shared_ptr<ReflexFifoHold> sleepWait(const VkSemaphore semaphore, const uint64_t value) {
    const VkSemaphoreWaitInfo info{
        .sType = VK_STRUCTURE_TYPE_SEMAPHORE_WAIT_INFO,
        .semaphoreCount = 1,
        .pSemaphores = &semaphore,
        .pValues = &value,
    };
    return reflexSleepWait(&info);
}
void sleepSignalMatchesOnlyItsWait() {
    const auto sleepSwapchain = handle<VkSwapchainKHR>(0x3100);
    const auto semaphore = handle<VkSemaphore>(0x3200);
    const auto other = handle<VkSemaphore>(0x3201);
    // No entry before the swapchain's first present: a sleep records nothing.
    noteReflexSleepSignal(sleepSwapchain, semaphore, 5);
    expect(!sleepWait(semaphore, 5), "a sleep without an entry was recorded");
    const auto entry = ReflexFifoHoldRegistry::get(sleepSwapchain);
    noteReflexSleepSignal(sleepSwapchain, semaphore, 5);
    expect(sleepWait(semaphore, 5) == entry, "the recorded sleep's own wait did not match");
    expect(sleepWait(semaphore, 6) == entry, "a later value of the recorded sleep did not match");
    expect(!sleepWait(semaphore, 4), "an earlier value matched the recorded sleep");
    expect(!sleepWait(other, 5), "another semaphore matched the recorded sleep");
    noteReflexSleepSignal(sleepSwapchain, semaphore, 9);
    expect(!sleepWait(semaphore, 5) && sleepWait(semaphore, 9) == entry,
        "a later sleep did not replace the recorded value");
    noteReflexSleepSignal(sleepSwapchain, other, 1);
    expect(!sleepWait(semaphore, 9) && sleepWait(other, 1) == entry,
        "a sleep on a new semaphore kept the old one");
    expect(!ReflexSleepSemaphores::find(semaphore), "the replaced sleep semaphore is still indexed");
    eraseReflexFifoHold(sleepSwapchain);
    expect(!ReflexSleepSemaphores::find(other) && !ReflexFifoHoldRegistry::find(sleepSwapchain),
        "erase left the sleep semaphore or the entry behind");
}

VkResult VKAPI_CALL readinessReached(VkDevice, const VkSemaphoreWaitInfo*, uint64_t) { return VK_SUCCESS; }
VkResult VKAPI_CALL readinessNotReached(VkDevice, const VkSemaphoreWaitInfo*, uint64_t) { return VK_TIMEOUT; }

// TF3b: the sleep hold holds for a batch only when its readiness is reached, and then until its generated outputs finish.
void sleepHoldHoldsOnlyReadyBatches() {
    using Clock = FifoSleepHold::Clock;
    const auto device = handle<VkDevice>(0x3300);
    const auto semaphore = handle<VkSemaphore>(0x3301);
    FifoSleepHold hold;
    expect(holdForFifoBacklog(hold, FifoSleepHold::Clock::time_point::max(), false).seq == 0, "an empty hold named a batch");

    // Readiness not reached: no hold, and no wait for the batch.
    hold.publish({.seq = 5, .ready = {device, semaphore, 17, readinessNotReached}}, 0);
    const auto polled = Clock::now();
    expect(holdForFifoBacklog(hold, FifoSleepHold::Clock::time_point::max(), false).seq == 0 && Clock::now() - polled < 100ms,
        "a batch whose readiness was not reached was held for");

    // Readiness reached, outputs still due: hold until they finish, then return the batch.
    hold.publish({.seq = 6, .ready = {device, semaphore, 17, readinessReached}}, 0);
    std::thread finisher([&hold, device, semaphore] {
        std::this_thread::sleep_for(5ms);
        hold.publish({.seq = 6, .ready = {device, semaphore, 17, readinessReached}}, 6);
    });
    const auto held = holdForFifoBacklog(hold, FifoSleepHold::Clock::time_point::max(), true);
    finisher.join();
    expect(held.seq == 6 && held.time > Clock::duration::zero() && held.time < 1s,
        "a ready batch's outputs did not hold the sleep until they finished");

    // No readiness wait counts as ready; the wait ends at the bound when nothing finishes.
    hold.publish({.seq = 7}, 6);
    const auto bounded = Clock::now();
    expect(holdForFifoBacklog(hold, FifoSleepHold::Clock::time_point::max(), false).seq == 7 && Clock::now() - bounded < 2s,
        "a batch without a readiness wait was not held for");

    // The caller's timeout end bounds the hold before ReleaseGate::maxDelay does.
    const auto limited = Clock::now();
    expect(holdForFifoBacklog(hold, limited + 20ms, false).seq == 7 && Clock::now() - limited < 200ms,
        "the hold outlived the caller's timeout");
}
}

int main() {
    intervalRule();
    forwardsOnlyChanges();
    reSendDropsPNext();
    driverResultIsReturned();
    nullRequestDisablesReflex();
    failedCapUpdateIsNotApplied();
    lowLatencyStateFollowsTheLastRequest();
    concurrentRequestsKeepDriverState();
    sleepSignalMatchesOnlyItsWait();
    sleepHoldHoldsOnlyReadyBatches();
    std::cout << "reflex frame limit tests passed\n";
}

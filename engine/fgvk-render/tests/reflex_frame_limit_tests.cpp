/* SPDX-License-Identifier: GPL-3.0-or-later */
#include "swapchain/reflex_fifo_hold.hpp"
#include "swapchain/reflex_frame_limit.hpp"

#include <chrono>
#include <cstdint>
#include <cstdlib>
#include <iostream>
#include <limits>
#include <memory>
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
}

// SG1: a recorded sleep matches only a wait on its own semaphore at its value or later, and a later sleep replaces it.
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

// SG1: the screen gate waits for the source two before the newest one the present handed over, in that context. With nothing
// handed over, or no frames, nothing is held. A note of the source, or a new context, releases it. Erasing the swapchain stops
// its frames.
void screenGateHoldsForNewestMinusOne() {
    using Clock = ReleaseGate::Clock;
    const auto gateSwapchain = handle<VkSwapchainKHR>(0x3300);
    const auto frames = std::make_shared<ScreenFrames>();
    const auto entry = ReflexFifoHoldRegistry::get(gateSwapchain);
    const auto none = holdForScreenFrames(*entry, Clock::time_point::max(), true);
    expect(none.source == 0 && none.time == Clock::duration::zero(), "a gate without frames was held");
    entry->setGate(frames, 400, 0);
    expect(holdForScreenFrames(*entry, Clock::time_point::max(), false).source == 0, "a gate with no source was held");
    // Newest source 5 waits for 4. Nothing shown yet, so the wait ends at ReleaseGate::maxDelay.
    frames->note(400, 2);
    entry->setGate(frames, 400, 5);
    const auto timedOut = holdForScreenFrames(*entry, Clock::time_point::max(), true);
    expect(timedOut.source == 4, "the gate did not name the newest source minus one");
    expect(timedOut.time >= 200ms && timedOut.time < 5s, "the gate did not hold for its bound");
    // Source 4 shown: the wait returns at once.
    frames->note(400, 4);
    const auto shown = holdForScreenFrames(*entry, Clock::time_point::max(), true);
    expect(shown.source == 4 && shown.time < 5s, "a shown source held the gate");
    // The caller's timeout end bounds the wait too.
    entry->setGate(frames, 400, 9);
    const auto limited = holdForScreenFrames(*entry, Clock::now() + 20ms, false);
    expect(limited.source == 8, "the limited gate did not name its source");
    // A new context does not hold.
    frames->note(401, 1);
    entry->setGate(frames, 400, 9);
    expect(holdForScreenFrames(*entry, Clock::time_point::max(), false).source == 8,
        "a gate on an old context was not named");
    const auto gated = holdForScreenFrames(*entry, Clock::time_point::max(), true);
    expect(gated.time < 5s, "a new context held the gate");
    // Destroy stops the frames, so a waiter returns at once.
    eraseReflexFifoHold(gateSwapchain);
    expect(!frames->accepting(), "erase left the screen frames accepting");
    expect(!ReflexFifoHoldRegistry::find(gateSwapchain), "erase left the entry behind");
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
    screenGateHoldsForNewestMinusOne();
    std::cout << "reflex frame limit tests passed\n";
}
